//! `forge cri`: an opt-in Kubernetes CRI (runtime.v1) gRPC server, the one long-running piece of forge.
//! A pod sandbox is a `forge net` holder; its containers share the holder's network namespace (localhost
//! between them, as Kubernetes expects). Each container is a `forge cri --launch` child running
//! `linux::run`, like `forge run`; the server turns its output into the CRI log format.

use crate::image;
use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt};
use tonic::{Request, Response, Status};

#[allow(clippy::all, dead_code)]
mod api {
    tonic::include_proto!("runtime.v1");
}
use api::image_service_server::{ImageService, ImageServiceServer};
use api::runtime_service_server::{RuntimeService, RuntimeServiceServer};
use api::*;

const RUNNING: i32 = ContainerState::ContainerRunning as i32;
const EXITED: i32 = ContainerState::ContainerExited as i32;

#[derive(Serialize, Deserialize)]
struct Pod {
    id: String,
    config: PodSandboxConfig,
    created_at: i64,
    holder: u32,
    ready: bool,
}

#[derive(Serialize, Deserialize)]
struct Ctr {
    id: String,
    pod: String,
    config: ContainerConfig,
    log_path: String,
    created_at: i64,
    started_at: i64,
    finished_at: i64,
    exit_code: i32,
    /// Pid of its `forge cri --launch` process; 0 before start.
    pid: u32,
    state: i32,
}

/// Everything the server knows, saved whole to `data_dir()/cri/state.json` after every change.
#[derive(Serialize, Deserialize, Default)]
struct State {
    pods: Vec<Pod>,
    ctrs: Vec<Ctr>,
    /// References pulled through CRI, for ListImages.
    // shortcut: images pulled with `forge pull` aren't listed (ImageStatus still finds them); scan images/ if a kubelet's GC needs them.
    images: Vec<String>,
}

/// What a launcher needs to start one container.
#[derive(Serialize, Deserialize)]
struct Launch {
    config: ContainerConfig,
    holder: u32,
    hostname: String,
    scratch: PathBuf,
}

#[derive(Clone)]
struct Cri(Arc<Mutex<State>>);

pub fn main(listen: Option<String>, launch_json: Option<String>) -> Result<()> {
    // Before any runtime exists: linux::run unshares namespaces, which needs a single-threaded process.
    if let Some(json) = launch_json {
        std::process::exit(launch(&json)?);
    }
    let listen = listen.unwrap_or_else(|| format!("unix:///run/user/{}/forge/cri.sock", nix::unistd::getuid()));
    let path = PathBuf::from(listen.strip_prefix("unix://").context("--listen: only unix:// sockets are supported")?);
    if std::os::unix::net::UnixStream::connect(&path).is_ok() {
        bail!("{} is already being served", path.display());
    }
    let _ = fs::remove_file(&path); // a stale socket from a previous run
    fs::create_dir_all(path.parent().context("socket path has no directory")?)?;
    fs::create_dir_all(state_file().parent().unwrap())?;
    // One thread: `forge net` holders die with the thread that spawned them (pdeathsig), so it must never exit.
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let listener = tokio::net::UnixListener::bind(&path).with_context(|| format!("listen on {}", path.display()))?;
        // Whoever can connect runs containers as us.
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let cri = Cri(Arc::new(Mutex::new(recover())));
        eprintln!("forge: CRI runtime.v1 on unix://{}", path.display());
        tonic::transport::Server::builder()
            .add_service(RuntimeServiceServer::new(cri.clone()))
            .add_service(ImageServiceServer::new(cri))
            .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener))
            .await
            .context("serve CRI")
    })
}

/// Runs in the launcher: CRI's command/args over the image's entrypoint/cmd, env added to the image's.
fn launch(json: &str) -> Result<i32> {
    let l: Launch = serde_json::from_str(json)?;
    let c = l.config;
    let img = image::get(&c.image.as_ref().context("no image")?.image, false)?;
    let (entry, args) = if c.command.is_empty() { (img.entrypoint, if c.args.is_empty() { img.cmd } else { c.args }) } else { (c.command, c.args) };
    let mut env = if img.env.is_empty() { vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()] } else { img.env };
    env.extend(c.envs.iter().map(|kv| format!("{}={}", kv.key, kv.value)));
    let volumes = c
        .mounts
        .iter()
        .map(|m| {
            let host = fs::canonicalize(&m.host_path).with_context(|| format!("mount {}", m.host_path))?;
            Ok(crate::Volume { host, ctr: m.container_path.clone(), ro: m.readonly })
        })
        .collect::<Result<_>>()?;
    let uid = c.linux.as_ref().and_then(|l| l.security_context.as_ref()?.run_as_user.as_ref()).map(|u| u.value.to_string());
    let spec = crate::RunSpec {
        name: l.hostname,
        root: img.rootfs,
        cmd: entry.into_iter().chain(args).collect(),
        env,
        workdir: if c.working_dir.is_empty() { img.workdir } else { c.working_dir },
        user: uid.unwrap_or(img.user),
        volumes,
        ports: vec![],
        net: Some((l.holder, None)),
        scratch: Some(l.scratch),
        keep_scratch: false,
    };
    if spec.cmd.is_empty() {
        bail!("no command given and the image has none");
    }
    crate::linux::run(&spec)
}

fn state_file() -> PathBuf {
    image::data_dir().join("cri").join("state.json")
}

fn save(st: &State) {
    let tmp = state_file().with_extension("tmp");
    let r = serde_json::to_vec(st).map_err(anyhow::Error::from).and_then(|b| Ok(fs::write(&tmp, b)?)).and_then(|_| Ok(fs::rename(&tmp, state_file())?));
    if let Err(e) = r {
        eprintln!("forge: save CRI state: {e:#}");
    }
}

/// The last run's state, minus what died with it: pods whose holder is gone, and their containers.
// shortcut: holders die with the server (pdeathsig), so a restart drops every pod and kills its containers;
// give holders a parent of their own if pods must survive a runtime restart.
fn recover() -> State {
    let mut st: State = fs::read(state_file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    st.pods.retain(|p| alive(p.holder, "net"));
    let pods: Vec<String> = st.pods.iter().map(|p| p.id.clone()).collect();
    st.ctrs.retain(|c| {
        let live = c.state == RUNNING && alive(c.pid, "--launch");
        if live && !pods.contains(&c.pod) {
            kill_ctr(c.pid);
            let _ = kill(Pid::from_raw(c.pid as i32), Signal::SIGKILL);
        }
        pods.contains(&c.pod) && (c.state != RUNNING || live)
    });
    save(&st);
    st
}

/// Is `pid` still one of ours (its command line has `marker`), not a recycled pid?
fn alive(pid: u32, marker: &str) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == marker.as_bytes()))
}

/// SIGKILL the launcher's children (the container's PID 1): the pid namespace goes with it, and the
/// launcher still exits normally and removes its overlay scratch dir.
fn kill_ctr(launcher: u32) {
    let kids = fs::read_to_string(format!("/proc/{launcher}/task/{launcher}/children")).unwrap_or_default();
    for k in kids.split_whitespace().filter_map(|k| k.parse().ok()) {
        let _ = kill(Pid::from_raw(k), Signal::SIGKILL);
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

fn new_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{:016x}{:08x}{:08x}", now(), std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// RFC 3339 UTC with nanoseconds, as CRI log lines want; civil date from days after Howard Hinnant.
fn rfc3339(ns: i64) -> String {
    let (secs, nanos) = (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000));
    let (days, sod) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{nanos:09}Z", sod / 3600, sod % 3600 / 60, sod % 60)
}

/// Copy a container stream into its log, one `<time> <stream> F <line>` record per line.
// shortcut: lines are never split into `P` records, so one huge line is buffered whole; cap at 16 KiB if that bites.
async fn copy_log(r: Option<impl AsyncRead + Unpin>, stream: &str, log: Option<Arc<fs::File>>) {
    let Some(r) = r else { return };
    let mut r = tokio::io::BufReader::new(r);
    let mut line = Vec::new();
    while r.read_until(b'\n', &mut line).await.is_ok_and(|n| n > 0) {
        if let Some(f) = &log {
            let mut rec = format!("{} {stream} F ", rfc3339(now())).into_bytes();
            rec.extend_from_slice(line.strip_suffix(b"\n").unwrap_or(&line));
            rec.push(b'\n');
            let _ = (&**f).write_all(&rec); // O_APPEND: one write per record keeps the two streams' lines whole
        }
        line.clear();
    }
}

fn labels_match(selector: &HashMap<String, String>, labels: &HashMap<String, String>) -> bool {
    selector.iter().all(|(k, v)| labels.get(k) == Some(v))
}

/// Exact id, or (like crictl users type) a unique prefix of one.
fn find<'a, T>(items: &'a mut [T], id: &str, key: impl Fn(&T) -> &str) -> Result<&'a mut T, Status> {
    let mut hits = items.iter_mut().filter(|t| key(t) == id || (!id.is_empty() && key(t).starts_with(id)));
    match (hits.next(), hits.next()) {
        (Some(t), None) => Ok(t),
        (None, _) => Err(Status::not_found(format!("{id} not found"))),
        _ => Err(Status::invalid_argument(format!("{id} is ambiguous"))),
    }
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(format!("{e:#}"))
}

/// `sha256:` of the image's config, its OCI image id; None if the image isn't here.
fn image_id(reference: &str) -> Option<String> {
    use sha2::Digest;
    let config = fs::read(image::dir(reference).join("config.json")).ok()?;
    Some(format!("sha256:{}", sha2::Sha256::digest(config).iter().map(|b| format!("{b:02x}")).collect::<String>()))
}

/// The local reference for a reference or an image id.
fn find_image(st: &State, r: &str) -> Option<String> {
    if image_id(r).is_some() {
        return Some(r.to_string());
    }
    st.images.iter().find(|i| image_id(i).as_deref() == Some(r)).cloned()
}

fn api_image(reference: &str) -> Option<Image> {
    Some(Image {
        id: image_id(reference)?,
        repo_tags: vec![reference.to_string()],
        spec: Some(ImageSpec { image: reference.to_string(), ..Default::default() }),
        ..Default::default()
    })
}

impl Cri {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    fn running_pid(&self, id: &str) -> Option<u32> {
        self.lock().ctrs.iter().find(|c| c.id == id && c.state == RUNNING).map(|c| c.pid)
    }

    /// SIGTERM, then after `timeout` seconds SIGKILL; returns once the container has exited.
    async fn stop(&self, id: &str, timeout: i64) {
        let Some(pid) = self.running_pid(id) else { return };
        let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM); // the launcher forwards it to the command
        let mut deadline = Instant::now() + Duration::from_secs(timeout.max(0) as u64);
        let mut killed = false;
        while self.running_pid(id).is_some() {
            if Instant::now() >= deadline {
                // The container first, so the launcher cleans up; the launcher itself if it's still there.
                if killed {
                    let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
                } else {
                    kill_ctr(pid);
                }
                killed = true;
                deadline = Instant::now() + Duration::from_secs(2);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn stop_pod(&self, id: &str) -> Result<(), Status> {
        let (pod, ctrs) = {
            let mut st = self.lock();
            let pod = find(&mut st.pods, id, |p| &p.id)?.id.clone();
            (pod.clone(), st.ctrs.iter().filter(|c| c.pod == pod).map(|c| c.id.clone()).collect::<Vec<_>>())
        };
        for c in ctrs {
            self.stop(&c, 0).await;
        }
        let mut st = self.lock();
        let p = find(&mut st.pods, &pod, |p| &p.id)?;
        if p.ready && alive(p.holder, "net") {
            let _ = kill(Pid::from_raw(p.holder as i32), Signal::SIGKILL);
        }
        p.ready = false;
        save(&st);
        Ok(())
    }

    fn pod_status(p: &Pod) -> PodSandboxStatus {
        let c = &p.config;
        PodSandboxStatus {
            id: p.id.clone(),
            metadata: c.metadata.clone(),
            state: if p.ready { PodSandboxState::SandboxReady } else { PodSandboxState::SandboxNotready } as i32,
            created_at: p.created_at,
            // shortcut: pods get loopback only, no pod IP or CNI; wire a veth from the holder like `run --ip` when pods must be reachable.
            network: Some(PodSandboxNetworkStatus::default()),
            labels: c.labels.clone(),
            annotations: c.annotations.clone(),
            ..Default::default()
        }
    }

    fn ctr_status(c: &Ctr) -> ContainerStatus {
        let img = c.config.image.clone().unwrap_or_default();
        let reason = match (c.state, c.exit_code) {
            (EXITED, 0) => "Completed",
            (EXITED, _) => "Error",
            _ => "",
        };
        ContainerStatus {
            id: c.id.clone(),
            metadata: c.config.metadata.clone(),
            state: c.state,
            created_at: c.created_at,
            started_at: c.started_at,
            finished_at: c.finished_at,
            exit_code: c.exit_code,
            image_ref: image_id(&img.image).unwrap_or_default(),
            image: Some(img),
            reason: reason.into(),
            labels: c.config.labels.clone(),
            annotations: c.config.annotations.clone(),
            mounts: c.config.mounts.clone(),
            log_path: c.log_path.clone(),
            ..Default::default()
        }
    }
}

type Rpc<T> = Result<Response<T>, Status>;

#[tonic::async_trait]
impl RuntimeService for Cri {
    async fn version(&self, _: Request<VersionRequest>) -> Rpc<VersionResponse> {
        Ok(Response::new(VersionResponse {
            version: "0.1.0".into(),
            runtime_name: "forge".into(),
            runtime_version: env!("CARGO_PKG_VERSION").into(),
            runtime_api_version: "v1".into(),
        }))
    }

    async fn status(&self, _: Request<StatusRequest>) -> Rpc<StatusResponse> {
        let cond = |t: &str| RuntimeCondition { r#type: t.into(), status: true, ..Default::default() };
        Ok(Response::new(StatusResponse {
            status: Some(RuntimeStatus { conditions: vec![cond("RuntimeReady"), cond("NetworkReady")] }),
            ..Default::default()
        }))
    }

    async fn run_pod_sandbox(&self, req: Request<RunPodSandboxRequest>) -> Rpc<RunPodSandboxResponse> {
        let config = req.into_inner().config.ok_or_else(|| Status::invalid_argument("no config"))?;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(internal)?;
        let mut holder = tokio::process::Command::new(std::env::current_exe().map_err(internal)?)
            .arg("net")
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(theirs)))
            .process_group(0)
            .spawn()
            .map_err(internal)?;
        // The holder's "ready" carries its relay and DNS sockets, which a plain read drops: pods don't use them.
        ours.set_nonblocking(true).map_err(internal)?;
        let mut ours = tokio::net::UnixStream::from_std(ours).map_err(internal)?;
        if ours.read_exact(&mut [0u8; 5]).await.is_err() {
            let _ = holder.kill().await;
            return Err(Status::internal("network holder failed; see the server's stderr"));
        }
        let id = new_id();
        let pod = Pod { id: id.clone(), config, created_at: now(), holder: holder.id().unwrap_or(0), ready: true };
        {
            let mut st = self.lock();
            st.pods.push(pod);
            save(&st);
        }
        let (me, pod_id) = (self.clone(), id.clone());
        tokio::spawn(async move {
            let _ = holder.wait().await;
            let mut st = me.lock();
            if let Some(p) = st.pods.iter_mut().find(|p| p.id == pod_id) {
                p.ready = false;
                save(&st);
            }
        });
        Ok(Response::new(RunPodSandboxResponse { pod_sandbox_id: id }))
    }

    async fn stop_pod_sandbox(&self, req: Request<StopPodSandboxRequest>) -> Rpc<StopPodSandboxResponse> {
        self.stop_pod(&req.into_inner().pod_sandbox_id).await?;
        Ok(Response::new(StopPodSandboxResponse {}))
    }

    async fn remove_pod_sandbox(&self, req: Request<RemovePodSandboxRequest>) -> Rpc<RemovePodSandboxResponse> {
        let id = req.into_inner().pod_sandbox_id;
        if let Err(e) = self.stop_pod(&id).await {
            // Removing what is already gone succeeds, per CRI.
            return if e.code() == tonic::Code::NotFound { Ok(Response::new(RemovePodSandboxResponse {})) } else { Err(e) };
        }
        let mut st = self.lock();
        let pod = find(&mut st.pods, &id, |p| &p.id)?.id.clone();
        st.pods.retain(|p| p.id != pod);
        st.ctrs.retain(|c| c.pod != pod);
        save(&st);
        Ok(Response::new(RemovePodSandboxResponse {}))
    }

    async fn pod_sandbox_status(&self, req: Request<PodSandboxStatusRequest>) -> Rpc<PodSandboxStatusResponse> {
        let mut st = self.lock();
        let p = find(&mut st.pods, &req.into_inner().pod_sandbox_id, |p| &p.id)?;
        Ok(Response::new(PodSandboxStatusResponse { status: Some(Self::pod_status(p)), ..Default::default() }))
    }

    async fn list_pod_sandbox(&self, req: Request<ListPodSandboxRequest>) -> Rpc<ListPodSandboxResponse> {
        let f = req.into_inner().filter.unwrap_or_default();
        let st = self.lock();
        let items = st
            .pods
            .iter()
            .map(Self::pod_status)
            .filter(|p| f.id.is_empty() || p.id.starts_with(&f.id))
            .filter(|p| f.state.as_ref().is_none_or(|s| s.state == p.state))
            .filter(|p| labels_match(&f.label_selector, &p.labels))
            .map(|p| PodSandbox {
                id: p.id,
                metadata: p.metadata,
                state: p.state,
                created_at: p.created_at,
                labels: p.labels,
                annotations: p.annotations,
                runtime_handler: p.runtime_handler,
            })
            .collect();
        Ok(Response::new(ListPodSandboxResponse { items }))
    }

    async fn create_container(&self, req: Request<CreateContainerRequest>) -> Rpc<CreateContainerResponse> {
        let req = req.into_inner();
        let config = req.config.ok_or_else(|| Status::invalid_argument("no config"))?;
        let mut st = self.lock();
        let pod = find(&mut st.pods, &req.pod_sandbox_id, |p| &p.id)?;
        if !pod.ready {
            return Err(Status::failed_precondition(format!("pod {} is not ready", pod.id)));
        }
        let log_path = if config.log_path.is_empty() { String::new() } else { Path::new(&pod.config.log_directory).join(&config.log_path).display().to_string() };
        let ctr = Ctr { id: new_id(), pod: pod.id.clone(), config, log_path, created_at: now(), started_at: 0, finished_at: 0, exit_code: 0, pid: 0, state: ContainerState::ContainerCreated as i32 };
        let id = ctr.id.clone();
        st.ctrs.push(ctr);
        save(&st);
        Ok(Response::new(CreateContainerResponse { container_id: id }))
    }

    async fn start_container(&self, req: Request<StartContainerRequest>) -> Rpc<StartContainerResponse> {
        let id = req.into_inner().container_id;
        let (launch, log_path) = {
            let mut st = self.lock();
            let c = find(&mut st.ctrs, &id, |c| &c.id)?;
            if c.state != ContainerState::ContainerCreated as i32 {
                return Err(Status::failed_precondition(format!("container {} was already started", c.id)));
            }
            let (config, log_path, pod_id, id) = (c.config.clone(), c.log_path.clone(), c.pod.clone(), c.id.clone());
            let pod = find(&mut st.pods, &pod_id, |p| &p.id)?;
            if !pod.ready {
                return Err(Status::failed_precondition(format!("pod {} is not ready", pod.id)));
            }
            let meta = pod.config.metadata.clone().unwrap_or_default();
            let hostname = [&pod.config.hostname, &meta.name].into_iter().find(|h| !h.is_empty()).cloned().unwrap_or_else(|| "forge".into());
            let scratch = image::data_dir().join("containers").join(format!("cri-{id}"));
            (Launch { config, holder: pod.holder, hostname, scratch }, log_path)
        };
        let log = if log_path.is_empty() {
            None
        } else {
            let p = Path::new(&log_path);
            fs::create_dir_all(p.parent().unwrap_or(Path::new("/"))).map_err(internal)?;
            Some(Arc::new(fs::OpenOptions::new().create(true).append(true).open(p).map_err(internal)?))
        };
        let json = serde_json::to_string(&launch).map_err(internal)?;
        let mut child = tokio::process::Command::new(std::env::current_exe().map_err(internal)?)
            .args(["cri", "--launch", &json])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0) // the server's Ctrl-C isn't the containers'
            .spawn()
            .map_err(internal)?;
        {
            let mut st = self.lock();
            let c = find(&mut st.ctrs, &id, |c| &c.id)?;
            (c.pid, c.started_at, c.state) = (child.id().unwrap_or(0), now(), RUNNING);
            save(&st);
        }
        let (me, out, err) = (self.clone(), child.stdout.take(), child.stderr.take());
        tokio::spawn(async move {
            // Logs drain first: the streams close when the container's last process is gone.
            tokio::join!(copy_log(out, "stdout", log.clone()), copy_log(err, "stderr", log));
            let code = child.wait().await.ok().and_then(|s| s.code().or(s.signal().map(|n| 128 + n))).unwrap_or(255);
            let mut st = me.lock();
            if let Some(c) = st.ctrs.iter_mut().find(|c| c.id == id) {
                (c.state, c.exit_code, c.finished_at) = (EXITED, code, now());
                save(&st);
            }
        });
        Ok(Response::new(StartContainerResponse {}))
    }

    async fn stop_container(&self, req: Request<StopContainerRequest>) -> Rpc<StopContainerResponse> {
        let req = req.into_inner();
        let id = find(&mut self.lock().ctrs, &req.container_id, |c| &c.id)?.id.clone();
        self.stop(&id, req.timeout).await;
        Ok(Response::new(StopContainerResponse {}))
    }

    async fn remove_container(&self, req: Request<RemoveContainerRequest>) -> Rpc<RemoveContainerResponse> {
        let req = req.into_inner();
        let Ok(id) = find(&mut self.lock().ctrs, &req.container_id, |c| &c.id).map(|c| c.id.clone()) else {
            return Ok(Response::new(RemoveContainerResponse {}));
        };
        self.stop(&id, 0).await;
        let mut st = self.lock();
        st.ctrs.retain(|c| c.id != id);
        save(&st);
        Ok(Response::new(RemoveContainerResponse {}))
    }

    async fn list_containers(&self, req: Request<ListContainersRequest>) -> Rpc<ListContainersResponse> {
        let f = req.into_inner().filter.unwrap_or_default();
        let st = self.lock();
        let containers = st
            .ctrs
            .iter()
            .filter(|c| f.id.is_empty() || c.id.starts_with(&f.id))
            .filter(|c| f.pod_sandbox_id.is_empty() || c.pod.starts_with(&f.pod_sandbox_id))
            .filter(|c| f.state.as_ref().is_none_or(|s| s.state == c.state))
            .filter(|c| labels_match(&f.label_selector, &c.config.labels))
            .map(|c| {
                let s = Self::ctr_status(c);
                Container {
                    id: s.id,
                    pod_sandbox_id: c.pod.clone(),
                    metadata: s.metadata,
                    image: s.image,
                    image_ref: s.image_ref,
                    state: s.state,
                    created_at: s.created_at,
                    labels: s.labels,
                    annotations: s.annotations,
                    ..Default::default()
                }
            })
            .collect();
        Ok(Response::new(ListContainersResponse { containers }))
    }

    async fn container_status(&self, req: Request<ContainerStatusRequest>) -> Rpc<ContainerStatusResponse> {
        let mut st = self.lock();
        let c = find(&mut st.ctrs, &req.into_inner().container_id, |c| &c.id)?;
        Ok(Response::new(ContainerStatusResponse { status: Some(Self::ctr_status(c)), ..Default::default() }))
    }
}

#[tonic::async_trait]
impl ImageService for Cri {
    async fn list_images(&self, _: Request<ListImagesRequest>) -> Rpc<ListImagesResponse> {
        let images = self.lock().images.iter().filter_map(|r| api_image(r)).collect();
        Ok(Response::new(ListImagesResponse { images }))
    }

    async fn image_status(&self, req: Request<ImageStatusRequest>) -> Rpc<ImageStatusResponse> {
        let r = req.into_inner().image.unwrap_or_default().image;
        let image = find_image(&self.lock(), &r).and_then(|r| api_image(&r));
        Ok(Response::new(ImageStatusResponse { image, ..Default::default() }))
    }

    async fn pull_image(&self, req: Request<PullImageRequest>) -> Rpc<PullImageResponse> {
        // shortcut: registry credentials (`auth`) are ignored; public images only.
        let r = req.into_inner().image.unwrap_or_default().image;
        let pull = r.clone();
        tokio::task::spawn_blocking(move || image::get(&pull, true)).await.map_err(internal)?.map_err(internal)?;
        let mut st = self.lock();
        if !st.images.contains(&r) {
            st.images.push(r.clone());
            save(&st);
        }
        Ok(Response::new(PullImageResponse { image_ref: image_id(&r).unwrap_or(r) }))
    }

    async fn remove_image(&self, req: Request<RemoveImageRequest>) -> Rpc<RemoveImageResponse> {
        let r = req.into_inner().image.unwrap_or_default().image;
        let Some(r) = find_image(&self.lock(), &r) else { return Ok(Response::new(RemoveImageResponse {})) };
        // Its files belong to subordinate uids: delete as root of our user namespace.
        let st = tokio::process::Command::new(std::env::current_exe().map_err(internal)?)
            .args(["unshare", "--", "rm", "-rf"])
            .arg(image::dir(&r))
            .status()
            .await
            .map_err(internal)?;
        if !st.success() {
            return Err(Status::internal(format!("remove image {r}: {st}")));
        }
        let mut s = self.lock();
        s.images.retain(|i| *i != r);
        save(&s);
        Ok(Response::new(RemoveImageResponse {}))
    }

    async fn image_fs_info(&self, _: Request<ImageFsInfoRequest>) -> Rpc<ImageFsInfoResponse> {
        // shortcut: usage of the whole filesystem holding the images, not of the images alone.
        let dir = image::data_dir().join("images");
        let v = nix::sys::statvfs::statvfs(&dir).map_err(internal)?;
        let used = |total: u64, free: u64| Some(UInt64Value { value: total.saturating_sub(free) });
        Ok(Response::new(ImageFsInfoResponse {
            image_filesystems: vec![FilesystemUsage {
                timestamp: now(),
                fs_id: Some(FilesystemIdentifier { mountpoint: dir.display().to_string() }),
                used_bytes: used(v.blocks() * v.fragment_size(), v.blocks_free() * v.fragment_size()),
                inodes_used: used(v.files(), v.files_free()),
            }],
            ..Default::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats_cri_log_times() {
        assert_eq!(super::rfc3339(0), "1970-01-01T00:00:00.000000000Z");
        assert_eq!(super::rfc3339(1_475_713_029_669_794_202), "2016-10-06T00:17:09.669794202Z");
        assert_eq!(super::rfc3339(951_782_400_000_000_007), "2000-02-29T00:00:00.000000007Z");
    }
}
