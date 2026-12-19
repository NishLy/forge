//! `forge agent`: the opt-in node agent that `forge cluster up` drives over HTTP+JSON, in TLS (link.rs).
//!
//! - `GET /node`: name, capacity and current allocations ([`NodeInfo`]).
//! - `GET /replicas`: every replica with pid, health and published host ports ([`Rep`]).
//! - `POST /replicas`: start one ([`StartReq`]); the agent picks the host ports.
//! - `DELETE /replicas/<project>/<name>`: SIGTERM, then SIGKILL after a grace period.
//! - `CONNECT /port/<port>`: after `200`, the link carries a connection to that published port of a replica.
//!
//! Every request needs `Authorization: Bearer <token>` and the caller's `Forge-Cluster` version. Replicas are `forge run` children, probed
//! and cgroup-limited the way `forge up` does it, and listed in `$XDG_DATA_HOME/forge/agent/state.json`.
//!
//! Restart: replicas run in their own process groups and log to `agent/logs/`, so they outlive the
//! agent. A restarted agent adopts each listed replica whose pid is still its `forge run` (the
//! [`alive`] check) and drops the rest. Adopted replicas keep their last health and are probed as
//! before, since a probe needs only the run pid; their exit is seen by polling the pid, as they are
//! no longer our children. A replica that was stopping is stopped again.

use super::health;
use super::link::{self, API, API_HEADER, Head, Link, Server};
use super::up::{GRACE, More, Spec, cgroup, cgroup_parent, probe_for, run_command, write_private};
use super::{alive, named_volume, volume_arg};
use crate::image::data_dir;
use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HealthReq {
    /// Run in the container, exit 0 = healthy; None = TCP connect to the first port, or just running.
    pub cmd: Option<Vec<String>>,
    pub interval_secs: u64,
    pub retries: u32,
}

/// `POST /replicas`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StartReq {
    pub project: String,
    pub service: String,
    pub name: String,
    /// Spec hash label: a restarted controller adopts replicas whose hash matches.
    pub spec: String,
    /// An OCI image reference (no local paths).
    pub image: String,
    pub cmd: Vec<String>,
    /// `KEY=VALUE`.
    pub env: Vec<String>,
    /// Named volumes only, `name:/path[:ro]`; each lives on this node, under the agent's data dir.
    pub volumes: Vec<String>,
    /// Container ports to publish on the node's loopback; the controller reaches them through the agent.
    pub ports: Vec<u16>,
    /// Requests, checked against the node's capacity; 0 = none (and no cgroup limit).
    pub cpus: f64,
    pub memory_mb: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] // so that an upgrade changes no hash
    pub cap_add: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<u64>,
    pub check: HealthReq,
}

/// One replica, as `GET /replicas` lists it and the state file keeps it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Rep {
    #[serde(flatten)]
    pub req: StartReq,
    pub pid: u32,
    /// (container port, host port).
    pub published: Vec<(u16, u16)>,
    /// starting | healthy | unhealthy | stopping
    pub health: String,
    /// Unix seconds; the start deadline survives an agent restart.
    pub started: u64,
    pub cgroup: Option<PathBuf>,
}

/// `GET /node`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NodeInfo {
    pub name: String,
    pub cpus: f64,
    pub memory_mb: u64,
    pub used_cpus: f64,
    pub used_memory_mb: u64,
    pub replicas: usize,
    /// `project/volume` of every volume with data (or a replica) here -> when it was last in use, in Unix seconds
    /// (0: not known). None from an agent too old to say.
    #[serde(default)]
    pub volumes: Option<BTreeMap<String, u64>>,
    /// What it speaks ([`API`]); 0 from an older forge.
    #[serde(default)]
    pub api: u32,
}

#[derive(Serialize, Deserialize, Default)]
struct AgentState {
    pid: u32,
    replicas: Vec<Rep>,
    #[serde(default)]
    volumes: BTreeMap<String, u64>,
}

struct Agent {
    name: String,
    cpus: f64,
    memory_mb: u64,
    token: String,
    ip: IpAddr,
    dir: PathBuf,
    cgroup: Option<(PathBuf, String)>,
    cg_warned: Mutex<HashSet<&'static str>>,
    reps: Mutex<Vec<Rep>>,
    /// When each volume's last replica ended. Locked after `reps`.
    used: Mutex<BTreeMap<String, u64>>,
    /// One pull at a time: two pulls of an image would share its temp dir.
    pulls: Mutex<()>,
}

/// How long a request may take to arrive.
const ARRIVE: Duration = Duration::from_secs(10);

type Reply = std::result::Result<Value, (u16, String)>;

pub fn agent(listen: SocketAddr, token_file: &Path, insecure_http: bool, name: Option<String>, cpus: Option<f64>, memory_mb: Option<u64>) -> Result<()> {
    if insecure_http && !private(listen.ip()) {
        bail!("--listen {listen}: with --insecure-http, anyone who can reach that address or sits on the way could read the token; leave the option out for TLS, or use a private or VPN (WireGuard, Tailscale) address");
    }
    let token = fs::read_to_string(token_file).with_context(|| format!("token file {}", token_file.display()))?.trim().to_string();
    if token.len() < 16 {
        bail!("{}: token must be at least 16 characters", token_file.display());
    }
    let dir = data_dir().join("agent");
    fs::create_dir_all(dir.join("logs"))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?; // the state and the logs may have secrets
    let st: AgentState = fs::read(dir.join("state.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if st.pid != std::process::id() && alive(st.pid, "agent") {
        bail!("an agent (pid {}) already uses {}", st.pid, dir.display());
    }
    let (adopted, gone): (Vec<Rep>, Vec<Rep>) = st.replicas.into_iter().partition(|r| alive(r.pid, &r.req.name));
    let mut used = st.volumes;
    used.extend(gone.iter().flat_map(|r| volumes(&r.req)).map(|v| (v, now_secs())));
    for r in gone.iter().filter_map(|r| r.cgroup.as_ref()) {
        let _ = fs::remove_dir(r);
    }
    let (key, key_name) = link::identity(&dir)?;
    let server = Arc::new(Server::new((!insecure_http).then_some(key))?);
    let listener = TcpListener::bind(listen).with_context(|| format!("listen {listen}"))?;
    crate::fwd::raise_nofile();
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string();
    let a = Arc::new(Agent {
        name: name.unwrap_or(host),
        cpus: cpus.unwrap_or_else(|| thread::available_parallelism().map_or(1, |n| n.get()) as f64),
        memory_mb: memory_mb.unwrap_or_else(mem_total_mb),
        token,
        ip: Ipv4Addr::LOCALHOST.into(),
        dir,
        cgroup: cgroup_parent(),
        cg_warned: Mutex::default(),
        reps: Mutex::new(adopted),
        used: Mutex::new(used),
        pulls: Mutex::default(),
    });
    let reps = a.reps.lock().unwrap();
    a.save(&reps);
    for r in reps.iter() {
        println!("forge agent: adopted {}/{} (pid {})", r.req.project, r.req.name, r.pid);
        if r.health == "stopping" {
            terminate(r.pid, r.req.name.clone());
        }
        let (a, p, n) = (a.clone(), r.req.project.clone(), r.req.name.clone());
        thread::spawn(move || a.monitor(&p, &n));
    }
    drop(reps);
    crate::image::list::sweep_containers(); // replicas SIGKILLed while no agent watched
    println!("forge agent {}: listening on {listen} ({} cpus, {} MiB)", a.name, a.cpus, a.memory_mb);
    println!("forge agent {}: for the nodes file: {{ addr = \"{}\", {} }}", a.name, listener.local_addr()?, if insecure_http { "insecure_http = true".into() } else { format!("key = \"{key_name}\"") });
    loop {
        match listener.accept() {
            Ok((sock, _)) => {
                let (a, server) = (a.clone(), server.clone());
                link::spawn(move || {
                    if let Ok((head, link)) = server.accept(sock, ARRIVE) {
                        a.handle(head, link);
                    }
                });
            }
            Err(_) => thread::sleep(Duration::from_millis(100)), // as with no file descriptor left
        }
    }
}

/// An address that only this machine, its own network or a VPN reaches.
fn private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        // 100.64.0.0/10 is shared address space, which Tailscale uses.
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local() || u32::from(ip) >> 22 == 0x6440_0000 >> 22,
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn mem_total_mb() -> u64 {
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    info.lines().find_map(|l| l.strip_prefix("MemTotal:")?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()).unwrap_or(0) / 1024
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// `project/volume` of each named volume a replica uses.
pub(super) fn volumes(r: &StartReq) -> Vec<String> {
    r.volumes.iter().filter_map(|v| Some(format!("{}/{}", r.project, named_volume(v).ok()??.0))).collect()
}

/// The volumes under `dir` (`project/volume`) that have data.
fn filled(dir: &Path) -> Vec<String> {
    let list = |d: &Path| fs::read_dir(d).into_iter().flatten().flatten();
    list(dir)
        .flat_map(|p| list(&p.path()).map(move |v| (p.file_name(), v)))
        // One that its container's user closed to us has an owner, so count it as filled.
        .filter(|(_, v)| fs::read_dir(v.path()).map_or(true, |mut d| d.next().is_some()))
        .map(|(p, v)| format!("{}/{}", p.display(), v.file_name().display()))
        .collect()
}

/// Does `Authorization` carry our bearer token? Constant time in the token's bytes.
fn authorized(header: Option<&str>, token: &str) -> bool {
    let Some(got) = header.and_then(|h| h.strip_prefix("Bearer ")) else { return false };
    // Only the length leaks; the content is compared without an early exit.
    got.len() == token.len() && std::hint::black_box(got.bytes().zip(token.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y))) == 0
}

/// A name that is safe as a file name, a cgroup name and a `forge run` argument.
fn valid_name(s: &str) -> bool {
    (1..=63).contains(&s.len()) && s.starts_with(|c: char| c.is_ascii_alphanumeric()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// Everything that comes from the network, before it reaches a path or an argv.
fn validate(r: &StartReq) -> std::result::Result<(), String> {
    for (what, v) in [("project", &r.project), ("service", &r.service), ("name", &r.name)] {
        if !valid_name(v) {
            return Err(format!("bad {what} {v:?}"));
        }
    }
    if r.spec.len() != 16 || !r.spec.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("bad spec hash {:?}", r.spec));
    }
    // An image reference, never a directory: no leading `/`, `.` or `-`, no `..`.
    let img = &r.image;
    if !valid_name(img.split(['/', ':', '@']).next().unwrap_or("")) || img.contains("..") || !img.chars().all(|c| c.is_ascii_alphanumeric() || "_.-/:@".contains(c)) {
        return Err(format!("bad image {img:?}"));
    }
    for v in &r.volumes {
        if !matches!(named_volume(v), Ok(Some(_))) {
            return Err(format!("volume {v:?}: only named volumes (name:/path) are allowed"));
        }
    }
    crate::caps::with(&r.cap_add).map_err(|e| e.to_string())?;
    if r.pids == Some(0) {
        return Err("pids must be > 0".into());
    }
    if !r.cpus.is_finite() || r.cpus < 0.0 || r.ports.contains(&0) {
        return Err("bad cpus or port".into());
    }
    Ok(())
}

impl Agent {
    fn handle(self: &Arc<Self>, head: Head, mut link: Link) {
        let mut up = None;
        let (code, body) = match self.route(&head, &mut link, &mut up) {
            Ok(v) => (200, v),
            Err((code, e)) => (code, json!({ "error": e })),
        };
        if let Some(up) = up {
            if link.write_all(b"HTTP/1.1 200 \r\n\r\n").and_then(|()| link.flush()).is_ok() {
                let _ = link::pump(link, up);
            }
            return;
        }
        let _ = link::reply(&mut link, code, &body.to_string());
    }

    /// `up`: the connection to hand the link to, after a CONNECT.
    fn route(self: &Arc<Self>, head: &Head, link: &mut Link, up: &mut Option<TcpStream>) -> Reply {
        if !authorized(head.get("Authorization"), &self.token) {
            return Err((401, "missing or wrong bearer token".into()));
        }
        if head.get(API_HEADER) != Some(&API.to_string()) {
            return Err((400, "this agent and the `forge cluster` that asks have different forge versions; use the same on every machine".into()));
        }
        let ser = |v: serde_json::Result<Value>| v.map_err(|e| (500, e.to_string()));
        let (method, url) = (head.word(0), head.word(1));
        let parts: Vec<&str> = url.split('/').collect();
        match (method, parts.get(1..).unwrap_or(&[])) {
            ("GET", ["node"]) => ser(serde_json::to_value(self.info())),
            ("GET", ["replicas"]) => ser(serde_json::to_value(&*self.reps.lock().unwrap())),
            ("POST", ["replicas"]) => {
                let body = head.body(link, 1 << 20).map_err(|e| (400, e.to_string()))?;
                let r: StartReq = serde_json::from_slice(&body).map_err(|e| (400, e.to_string()))?;
                let rep = self.start(r)?;
                ser(serde_json::to_value(rep))
            }
            ("DELETE", ["replicas", project, name]) => self.stop(project, name),
            ("CONNECT", ["port", port]) => {
                *up = Some(self.dial(port)?);
                Ok(Value::Null)
            }
            _ => Err((404, format!("no route {method} {url}"))),
        }
    }

    fn info(&self) -> NodeInfo {
        let reps = self.reps.lock().unwrap();
        let used = self.used.lock().unwrap();
        let mut held = BTreeMap::new();
        for v in filled(&data_dir().join("volumes")) {
            let last = used.get(&v).copied().unwrap_or(0);
            held.insert(v, last);
        }
        held.extend(reps.iter().flat_map(|r| volumes(&r.req)).map(|v| (v, now_secs())));
        NodeInfo {
            name: self.name.clone(),
            cpus: self.cpus,
            memory_mb: self.memory_mb,
            used_cpus: reps.iter().map(|r| r.req.cpus).sum(),
            used_memory_mb: reps.iter().map(|r| r.req.memory_mb).sum(),
            replicas: reps.len(),
            volumes: Some(held),
            api: API,
        }
    }

    fn start(self: &Arc<Self>, r: StartReq) -> std::result::Result<Rep, (u16, String)> {
        validate(&r).map_err(|e| (400, e))?;
        let fail = |e: anyhow::Error| (500, format!("{e:#}"));
        let volumes = r.volumes.iter().map(|v| volume_arg(&r.project, v)).collect::<Result<Vec<_>>>().map_err(fail)?;
        // Pull before taking the replica lock, so listing stays fast during a pull.
        {
            let _one = self.pulls.lock().unwrap();
            crate::image::get(&r.image, false).map_err(fail)?;
        }
        let mut reps = self.reps.lock().unwrap();
        if reps.iter().any(|x| x.req.project == r.project && x.req.name == r.name) {
            return Err((409, format!("{}/{} exists", r.project, r.name)));
        }
        let (cpus, mem) = (reps.iter().map(|x| x.req.cpus).sum::<f64>(), reps.iter().map(|x| x.req.memory_mb).sum::<u64>());
        if cpus + r.cpus > self.cpus + 1e-9 || mem + r.memory_mb > self.memory_mb {
            return Err((409, format!("no room: {cpus}/{} cpus, {mem}/{} MiB used", self.cpus, self.memory_mb)));
        }
        // shortcut: the port is free when we look but could be taken before the replica binds; the replica then crashes and is rescheduled.
        let host_ports = r.ports.iter().map(|_| Ok(TcpListener::bind((self.ip, 0))?.local_addr()?.port())).collect::<Result<Vec<u16>>>().map_err(fail)?;
        let spec = Spec {
            target: r.image.clone(),
            build: None,
            image: None,
            cmd: r.cmd.clone(),
            env: r.env.clone(),
            volumes,
            ports: r.ports.iter().map(|p| ((self.ip, 0).into(), *p)).collect(),
            cpu_quota: (r.cpus > 0.0).then_some((r.cpus * 100_000.0) as u64),
            memory_mb: (r.memory_mb > 0).then_some(r.memory_mb),
            more: More { cap_add: r.cap_add.clone(), pids: r.pids, udp: vec![] },
        };
        let cg = cgroup(self.cgroup.as_ref(), &mut self.cg_warned.lock().unwrap(), format!("forge-agent-{}-{}", r.project, r.name), &spec);
        let log = fs::File::create(self.dir.join("logs").join(format!("{}-{}.log", r.project, r.name))).map_err(|e| fail(e.into()))?;
        let mut cmd = run_command(&crate::exe(), &spec, &r.name, vec![], (self.ip, &host_ports), cg.as_deref()).map_err(fail)?;
        cmd.current_dir(&self.dir).stdout(log.try_clone().map_err(|e| fail(e.into()))?).stderr(log);
        let mut child = cmd.spawn().map_err(|e| fail(e.into()))?;
        let pid = child.id();
        thread::spawn(move || child.wait());
        println!("forge agent: {}/{} starting (pid {pid})", r.project, r.name);
        let rep = Rep { published: r.ports.iter().copied().zip(host_ports).collect(), req: r, pid, health: "starting".into(), started: now_secs(), cgroup: cg };
        reps.push(rep.clone());
        self.save(&reps);
        let (a, p, n) = (self.clone(), rep.req.project.clone(), rep.req.name.clone());
        thread::spawn(move || a.monitor(&p, &n));
        Ok(rep)
    }

    fn stop(&self, project: &str, name: &str) -> Reply {
        let mut reps = self.reps.lock().unwrap();
        let r = reps.iter_mut().find(|r| r.req.project == project && r.req.name == name).ok_or((404, format!("no replica {project}/{name}")))?;
        if r.health != "stopping" {
            r.health = "stopping".into();
            terminate(r.pid, r.req.name.clone());
            self.save(&reps);
        }
        Ok(json!({ "stopping": name }))
    }

    /// Probe one replica until it exits, then forget it.
    fn monitor(self: Arc<Self>, project: &str, name: &str) {
        let mut next = Instant::now() + Duration::from_secs(1);
        let mut fails = 0;
        loop {
            thread::sleep(Duration::from_millis(500));
            let Some(r) = self.reps.lock().unwrap().iter().find(|r| r.req.project == project && r.req.name == name).cloned() else { return };
            if !alive(r.pid, name) {
                let mut reps = self.reps.lock().unwrap();
                reps.retain(|x| !(x.req.project == project && x.req.name == name));
                self.used.lock().unwrap().extend(volumes(&r.req).into_iter().map(|v| (v, now_secs())));
                self.save(&reps);
                drop(reps);
                println!("forge agent: {project}/{name} exited");
                // The container's processes leave the cgroup a moment after `forge run`.
                for _ in 0..20 {
                    if r.cgroup.as_ref().is_none_or(|c| fs::remove_dir(c).is_ok() || !c.exists()) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
                crate::image::list::sweep_containers(); // a SIGKILLed replica leaves its overlay
                return;
            }
            if r.health == "stopping" || r.health == "unhealthy" || Instant::now() < next {
                continue;
            }
            let h = &r.req.check;
            let interval = Duration::from_secs(h.interval_secs.max(1));
            let ok = health::probe(r.pid, &probe_for(h.cmd.as_ref(), r.req.ports.first().copied()), interval);
            let starting = r.health == "starting";
            let new = match (starting, ok) {
                (true, true) => "healthy",
                // Generous, as in `up`: the first start of an image also sets up its overlay.
                (true, false) if now_secs() > r.started + 30 + h.interval_secs * u64::from(h.retries) => "unhealthy",
                (true, false) => "starting",
                (false, true) => {
                    fails = 0;
                    "healthy"
                }
                (false, false) => {
                    fails += 1;
                    if fails >= h.retries.max(1) { "unhealthy" } else { "healthy" }
                }
            };
            next = Instant::now() + if new == "starting" { Duration::from_secs(1) } else { interval };
            let mut reps = self.reps.lock().unwrap();
            if let Some(x) = reps.iter_mut().find(|x| x.req.project == project && x.req.name == name && x.health == r.health)
                && x.health != new
            {
                println!("forge agent: {project}/{name} {new}");
                x.health = new.into();
                self.save(&reps);
            }
        }
    }

    /// Write then rename, so a restarted agent never reads half a file.
    /// A connection to a port that one of the replicas publishes, and to no other.
    fn dial(&self, port: &str) -> std::result::Result<TcpStream, (u16, String)> {
        let port: u16 = port.parse().map_err(|_| (400, format!("bad port {port:?}")))?;
        if !self.reps.lock().unwrap().iter().any(|r| r.published.iter().any(|(_, h)| *h == port)) {
            return Err((404, format!("no replica publishes port {port}")));
        }
        TcpStream::connect_timeout(&(self.ip, port).into(), Duration::from_secs(2)).map_err(|e| (502, e.to_string()))
    }

    fn save(&self, reps: &[Rep]) {
        let st = AgentState { pid: std::process::id(), replicas: reps.to_vec(), volumes: self.used.lock().unwrap().clone() };
        let tmp = self.dir.join("state.json.tmp");
        let res = serde_json::to_vec_pretty(&st).map_err(std::io::Error::other).and_then(|b| write_private(&tmp, &b)).and_then(|_| fs::rename(&tmp, self.dir.join("state.json")));
        if let Err(e) = res {
            eprintln!("forge agent: write state: {e}");
        }
    }
}

/// SIGTERM now, SIGKILL after the grace period if it's still the same process.
fn terminate(pid: u32, name: String) {
    let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
    thread::spawn(move || {
        let start = Instant::now();
        while alive(pid, &name) {
            if start.elapsed() > GRACE {
                let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_the_bearer_token() {
        let t = "0123456789abcdef";
        assert!(authorized(Some("Bearer 0123456789abcdef"), t));
        assert!(!authorized(Some("Bearer 0123456789abcdeX"), t));
        assert!(!authorized(Some("Bearer 0123456789abcde"), t));
        assert!(!authorized(Some("0123456789abcdef"), t));
        assert!(!authorized(Some("Basic 0123456789abcdef"), t));
        assert!(!authorized(None, t));
    }

    #[test]
    fn reports_volumes_with_data() {
        let d = std::env::temp_dir().join(format!("forge-agent-volumes-{}", std::process::id()));
        fs::create_dir_all(d.join("shop/data")).unwrap();
        fs::create_dir_all(d.join("shop/empty")).unwrap();
        fs::write(d.join("shop/data/f"), "").unwrap();
        assert_eq!(filled(&d), ["shop/data"]);
        fs::remove_dir_all(&d).unwrap();
        // An agent from before this says nothing, which isn't the same as having none.
        let old: NodeInfo = serde_json::from_str(r#"{"name":"a","cpus":1.0,"memory_mb":1,"used_cpus":0.0,"used_memory_mb":0,"replicas":0}"#).unwrap();
        assert_eq!(old.volumes, None);
    }

    #[test]
    fn plain_http_stays_on_private_addresses() {
        for (ip, ok) in [("127.0.0.2", true), ("10.0.0.5", true), ("192.168.1.2", true), ("100.101.1.2", true), ("100.128.0.1", false), ("169.254.1.1", true), ("::1", true), ("fd00::1", true), ("fe80::1", true), ("::ffff:10.0.0.1", true),
            ("0.0.0.0", false), ("::", false), ("8.8.8.8", false), ("100.63.0.1", false), ("2001:db8::1", false), ("::ffff:8.8.8.8", false)] {
            assert_eq!(private(ip.parse().unwrap()), ok, "{ip}");
        }
        let err = agent("0.0.0.0:0".parse().unwrap(), Path::new("/no/token"), true, None, None, None).unwrap_err();
        assert!(err.to_string().contains("--insecure-http"), "{err}");
    }

    #[test]
    fn rejects_requests_that_escape() {
        let ok = StartReq {
            project: "shop".into(),
            service: "web".into(),
            name: "web-1".into(),
            spec: "00112233aabbccdd".into(),
            image: "ghcr.io/org/app:1.2@sha256:ab".into(),
            cmd: vec![],
            env: vec![],
            volumes: vec!["data:/data".into()],
            ports: vec![80],
            cpus: 0.5,
            memory_mb: 64,
            cap_add: vec![],
            pids: None,
            check: HealthReq { cmd: None, interval_secs: 5, retries: 3 },
        };
        assert_eq!(validate(&ok), Ok(()));
        // The listing flattens the request into the replica: no field may collide.
        let rep = Rep { req: ok.clone(), pid: 7, published: vec![(80, 4000)], health: "healthy".into(), started: 1, cgroup: None };
        let back: Rep = serde_json::from_str(&serde_json::to_string(&rep).unwrap()).unwrap();
        assert_eq!((back.req, back.health), (ok.clone(), rep.health));
        assert!(!serde_json::to_string(&ok).unwrap().contains("cap_add") && !serde_json::to_string(&ok).unwrap().contains("pids"), "a new key changes no hash");
        let bad = |f: fn(&mut StartReq)| {
            let mut r = ok.clone();
            f(&mut r);
            validate(&r).is_err()
        };
        assert!(bad(|r| r.project = "../x".into()));
        assert!(bad(|r| r.name = "-x".into()));
        assert!(bad(|r| r.name = "a/b".into()));
        assert!(bad(|r| r.image = "/etc".into()));
        assert!(bad(|r| r.image = "./rootfs".into()));
        assert!(bad(|r| r.image = "a/../../b".into()));
        assert!(bad(|r| r.image = "--privileged".into()));
        assert!(bad(|r| r.volumes = vec!["/etc:/x".into()]));
        assert!(bad(|r| r.volumes = vec!["..:/x".into()]));
        assert!(bad(|r| r.spec = "zz".into()));
        assert!(bad(|r| r.cap_add = vec!["x".into()]));
        assert!(bad(|r| r.pids = Some(0)));
        assert!(bad(|r| r.cpus = f64::NAN));
    }
}
