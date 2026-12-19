use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// std's panic when the output is closed or its disk is full, which must not end a project. These replace them in every module below.
macro_rules! println {
    ($($t:tt)*) => { $crate::say(std::io::stdout().lock(), 1, format_args!($($t)*)) };
}
macro_rules! eprintln {
    ($($t:tt)*) => { $crate::say(std::io::stderr().lock(), 2, format_args!($($t)*)) };
}

#[cfg(target_os = "linux")]
mod fwd;
#[cfg(target_os = "linux")]
mod image;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod seccomp;
#[cfg(all(feature = "cri", target_os = "linux"))]
mod cri;
mod build;
mod caps;
mod config;
mod k8s;
#[cfg(target_os = "linux")]
mod dev;
#[cfg(target_os = "linux")]
mod mcp;
#[cfg(target_os = "linux")]
mod orch;
#[cfg(target_os = "linux")]
mod vm;
mod win_native;

/// Daemonless, rootless container runtime.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a command in a container. On Windows, experimental.
    Run {
        /// Run in the background, as a project named NAME: it restarts after a crash and can reach the internet.
        /// `forge rm NAME` stops and deletes it, but keeps its named volumes. Linux only.
        #[arg(short, long, conflicts_with_all = ["net", "cap_add", "pids"])]
        detach: bool,
        /// Container hostname (Linux) / AppContainer profile name (Windows).
        #[arg(long, default_value = "forge")]
        name: String,
        /// Mount a host path: HOST:CONTAINER[:ro] on Linux, HOST[:ro] on Windows (grants access to that folder).
        /// On Linux, a HOST without a `/` is a named volume: created on first use, and kept for the next run with the same --name.
        #[arg(short, long = "volume")]
        volumes: Vec<String>,
        /// Forward a host port into the container: [IP:]HOST_PORT:CONTAINER_PORT, with `/udp` at the end for UDP. Linux only.
        #[arg(short, long = "publish")]
        publish: Vec<String>,
        /// Set an environment variable: KEY=VALUE, or KEY to take the value from forge's own environment.
        #[arg(short, long = "env")]
        env: Vec<String>,
        /// Give the container's root a capability that it doesn't have by default, e.g. NET_ADMIN. Repeatable. Linux only.
        #[arg(long, value_name = "NAME")]
        cap_add: Vec<String>,
        /// Most processes and threads the container may have. Linux only, and not with --net.
        #[arg(long, default_value_t = PIDS, value_parser = clap::value_parser!(u64).range(1..))]
        pids: u64,
        /// Join the project network held by this `forge net` pid (used by `dev`/`up`). Linux only.
        /// Without --ip, share the holder's network namespace itself (like a CRI pod's containers).
        #[arg(long)]
        net: Option<u32>,
        /// This container's address on that network, on its own link.
        #[arg(long, requires = "net")]
        ip: Option<std::net::Ipv4Addr>,
        /// A local rootfs directory, or (Linux) an OCI image reference such as `alpine` or `ghcr.io/org/app:tag`.
        target: String,
        /// Command and arguments; for images this replaces the image's CMD (ENTRYPOINT is kept).
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Hold a project network (bridge 10.88.0.1/16) until killed; started by `dev`/`up`.
    #[command(hide = true)]
    Net {
        /// Don't end with what started it.
        #[arg(long)]
        keep: bool,
    },
    /// Answer the Windows host of forge's own VM (internal).
    #[command(hide = true)]
    VmAgent,
    /// Download (or refresh) an OCI image. Linux only for now.
    Pull { image: String },
    /// Package a rootfs dir, or a forge.toml service (built first), as a one-layer OCI image and push it. Linux only.
    Push {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        /// Push this service of FILE, with its cmd and env, instead of a SOURCE dir.
        #[arg(long)]
        service: Option<String>,
        /// SOURCE (omitted with --service) and REF, e.g. `./rootfs localhost:5000/app:v1`.
        #[arg(required = true, num_args = 1..=2, value_names = ["SOURCE", "REF"])]
        args: Vec<String>,
    },
    /// Run a host command as root of forge's user namespace (e.g. `rm -rf` image files owned by subuids). Linux only.
    Unshare {
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Incrementally build a project: steps from forge.build.toml, else its Dockerfile (Linux only), else
    /// detected Cargo/npm/Python/Go files. A Dockerfile gives a local image that `forge run` takes.
    Build {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Steps to run at once (default: CPU count).
        #[arg(short, long)]
        jobs: Option<usize>,
        /// Shared HTTP cache in the bazel-remote layout, e.g. http://cache:8080. Linux only for now.
        /// Bearer token: set FORGE_REMOTE_TOKEN, and FORGE_REMOTE_TOKEN_URL to send it to that URL only.
        #[arg(long)]
        remote_cache: Option<String>,
        /// Run uncached steps on a `forge cache serve --exec` worker at URL, which is also the remote cache. Linux only for now.
        #[arg(long, conflicts_with = "remote_cache")]
        remote_exec: Option<String>,
        /// Dockerfile: name the image, e.g. myapp or ghcr.io/me/app:v1 (default: a name made from the directory's).
        #[arg(short, long)]
        tag: Option<String>,
        /// Dockerfile: run every step again, with empty compiler caches.
        #[arg(long)]
        no_cache: bool,
        /// Dockerfile: build this stage, by its `AS` name or its number from 0, instead of the last one.
        #[arg(long)]
        target: Option<String>,
        /// Dockerfile: set an ARG, as NAME=VALUE. Repeatable.
        #[arg(long = "build-arg")]
        build_args: Vec<String>,
    },
    /// One Dockerfile step, read from stdin (internal, for `build`).
    #[command(hide = true)]
    BuildStep,
    /// Build a services file's `build` dir; print what `forge run` takes, then a digest (internal, for `up`).
    #[command(hide = true)]
    BuildService { dir: PathBuf },
    /// The build cache: serve a shared one, or delete this machine's.
    Cache {
        #[command(subcommand)]
        cmd: CacheCmd,
    },
    /// Run forge.toml's services in the foreground: dependency order, merged logs, hot reload. Linux only for now.
    Dev {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        /// Show only this service's logs.
        #[arg(long)]
        only: Option<String>,
        /// Keep this service attached to the terminal, stdin included, e.g. for a debugger prompt.
        #[arg(long)]
        debug: Option<String>,
    },
    /// Run a command inside a service started by `forge dev`, or a replica started by `forge up`. Linux only.
    Exec {
        /// SERVICE is a replica (e.g. api-1) of this services file's `forge up` project.
        #[arg(short, long)]
        file: Option<PathBuf>,
        service: String,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Start the services in a forge.toml and keep them running, in the foreground, until Ctrl-C. Linux only.
    Up {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        /// Run in the background: return once the project is started (not yet healthy). See `forge logs`.
        #[arg(short, long)]
        detach: bool,
        /// What `-d` starts: run the controller, log to the project's log, and replace it if it dies.
        #[arg(long, hide = true, conflicts_with = "detach")]
        keep: bool,
    },
    /// Start a project when the machine starts, with a systemd user service. Linux only.
    Enable {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
    },
    /// Undo `forge enable`. Linux only.
    Disable {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
    },
    /// Show the replicas of a project started with `forge up`. Linux only.
    Ps {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        /// Print every project as a JSON array.
        #[arg(long, conflicts_with = "file")]
        json: bool,
    },
    /// Show the end of the log of a project started with `forge up -d`. Linux only.
    Logs {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        /// Lines to show (at most the last 16 KiB).
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
        /// Only this replica's output, e.g. api-1.
        #[arg(long)]
        replica: Option<String>,
    },
    /// Print the local images as JSON. Linux only.
    Images,
    /// Delete a local image no container is running from. Linux only.
    Rmi { image: String },
    /// Search Docker Hub; prints JSON. Linux only.
    Search { term: String },
    /// Print every project's named volumes as JSON. Linux only.
    Volumes,
    /// Delete a named volume and its data, unless it is in use. Linux only.
    VolumeRm {
        #[arg(value_name = "PROJECT/NAME")]
        volume: String,
    },
    /// Have a running `forge up` or `forge cluster up` load forge.toml again and roll out what changed. Saving the file
    /// changes nothing until then. Linux only.
    Apply {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
    },
    /// Set how many replicas of a service run until the project stops; 0 stops the service. Linux only.
    Scale {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        service: String,
        replicas: u32,
    },
    /// Restart one replica, e.g. api-1. Linux only.
    Restart {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        replica: String,
    },
    /// Create a project that runs one image, and print its services file (start it with `forge up -d -f`). Linux only.
    Create {
        name: String,
        image: String,
        /// [IP:]HOST_PORT:CONTAINER_PORT[/udp]
        #[arg(short, long = "publish")]
        publish: Vec<String>,
        /// NAME:/path or /host/path:/path, optionally `:ro`.
        #[arg(short, long = "volume")]
        volumes: Vec<String>,
        /// KEY=VALUE
        #[arg(short, long = "env")]
        env: Vec<String>,
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Stop and delete a project made by `forge create`; its volumes are kept. Linux only.
    Rm { name: String },
    /// Print CPU, memory and network counters of every replica as JSON. Linux only.
    Stats,
    /// List a directory in a replica or a named volume as JSON, or read, write or delete a file there. Linux only.
    Files {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        #[arg(long, required_unless_present = "volume", conflicts_with = "volume")]
        replica: Option<String>,
        #[arg(long, value_name = "PROJECT/NAME")]
        volume: Option<String>,
        /// Print the file at PATH instead.
        #[arg(long, group = "op")]
        cat: bool,
        /// Write stdin to the file at PATH instead.
        #[arg(long, group = "op")]
        write: bool,
        /// Delete PATH (a directory with all it holds) instead.
        #[arg(long, group = "op")]
        rm: bool,
        #[arg(default_value = "/")]
        path: PathBuf,
    },
    /// Deploy forge.toml to a Kubernetes cluster: render manifests, apply, track rollouts. Linux only.
    K8s {
        #[command(subcommand)]
        cmd: k8s::Cmd,
    },
    /// Stop a project's replicas; named volumes are kept unless --volumes. Linux only.
    Down {
        #[arg(short, long, default_value = "forge.toml")]
        file: PathBuf,
        /// Also delete the project's named volumes.
        #[arg(long)]
        volumes: bool,
    },
    /// Experimental: run a node agent for `forge cluster`: a JSON API over TLS that runs replicas on this machine. It prints the line that names it in the nodes file. Linux only.
    Agent {
        /// Address to serve on, e.g. 10.0.0.5:7700. Replicas publish their ports on the node's loopback only.
        #[arg(long)]
        listen: SocketAddr,
        /// File holding the bearer token every request must carry.
        #[arg(long)]
        token_file: PathBuf,
        /// Serve plain HTTP instead of TLS, on a private address only: anyone on the way can read the token and the requests.
        #[arg(long)]
        insecure_http: bool,
        /// Node name (default: hostname).
        #[arg(long)]
        name: Option<String>,
        /// CPUs to offer (default: all).
        #[arg(long)]
        cpus: Option<f64>,
        /// Memory to offer in MiB (default: all).
        #[arg(long)]
        memory_mb: Option<u64>,
    },
    /// Experimental: run a forge.toml's services across node agents. Linux only.
    Cluster {
        #[command(subcommand)]
        cmd: ClusterCmd,
    },
    /// Experimental: serve the Kubernetes CRI (runtime.v1) over gRPC until killed, for a kubelet or crictl. Linux only.
    #[cfg(feature = "cri")]
    Cri {
        /// Socket to serve on [default: unix:///run/user/$UID/forge/cri.sock].
        #[arg(long, value_name = "unix:///PATH")]
        listen: Option<String>,
        /// Internal: run one CRI container, described in $FORGE_CRI_LAUNCH, as the server's child.
        #[arg(long, hide = true)]
        launch: bool,
    },
    /// Serve forge's commands as Model Context Protocol tools over stdio, for Claude and other MCP clients. Linux only.
    /// Containers get only host directories below the one this is started in. Build steps run on the host all the same,
    /// and a forge.toml can mount what it likes.
    Mcp {
        /// Let the tools use any file or directory of yours: in volumes, as a project or as a rootfs.
        #[arg(long)]
        allow_host_paths: bool,
    },
}

#[derive(Subcommand)]
enum ClusterCmd {
    /// Start the services on the nodes and keep them running, in the foreground. Ctrl-C ends only this controller: the
    /// replicas stay up, without their published ports, until `cluster up` or `cluster down`.
    Up(ClusterArgs),
    /// Show the project's replicas on every node.
    Ps(ClusterArgs),
    /// Stop the project's replicas on every node; named volumes are kept.
    Down(ClusterArgs),
}

#[derive(clap::Args)]
struct ClusterArgs {
    #[arg(short, long, default_value = "forge.toml")]
    file: PathBuf,
    /// The agents' addresses and keys, and the token file.
    #[arg(long, default_value = "nodes.toml")]
    nodes: PathBuf,
}

#[derive(Subcommand)]
enum CacheCmd {
    /// Delete cached build steps, Dockerfile layers and compiler caches. Images and containers stay. Linux only.
    Prune,
    /// Serve a build cache over HTTP in the bazel-remote layout, for `forge build --remote-cache`.
    Serve {
        /// Address to listen on, e.g. 0.0.0.0:9090.
        #[arg(long)]
        listen: String,
        #[arg(long)]
        dir: PathBuf,
        /// Require `Authorization: Bearer <token>` with the token in this file (clients set FORGE_REMOTE_TOKEN).
        /// Needed to listen on anything but loopback.
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Evict least recently used objects above this size.
        #[arg(long)]
        max_size_mb: Option<u64>,
        /// Also run build steps for `forge build --remote-exec`. They run as this user on this host, so this
        /// needs --token-file: anyone holding the token can run any command here.
        #[arg(long)]
        exec: bool,
    },
}

pub struct Volume {
    pub host: PathBuf,
    pub ctr: String,
    pub ro: bool,
}

/// Default most processes per container.
pub const PIDS: u64 = 4096;

pub struct RunSpec {
    pub name: String,
    pub root: PathBuf,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    /// Run the command as this user (image `User` syntax: name or uid, optional `:group`); empty = root.
    pub user: String,
    /// The capabilities that the command can have, as bits.
    pub caps: u64,
    /// Most processes of each user in the container; applies only to a container with a user namespace of its own (`net` None).
    pub pids: u64,
    pub volumes: Vec<Volume>,
    /// Published ports: host address, container port, UDP rather than TCP.
    pub ports: Vec<(SocketAddr, u16, bool)>,
    /// Project network to join: the holder's pid and our address on it (None: share the holder's netns).
    pub net: Option<(u32, Option<std::net::Ipv4Addr>)>,
    /// Images run on a throwaway overlay here (upper/work/merged), so the cached image stays clean.
    pub scratch: Option<PathBuf>,
    /// Leave it there afterwards: `forge build` makes its upper directory a layer.
    pub keep_scratch: bool,
}

fn parse_volume(s: &str) -> Result<Volume> {
    let (rest, ro) = match s.rsplit_once(':') {
        Some((r, "ro")) => (r, true),
        Some((r, "rw")) => (r, false),
        _ => (s, false),
    };
    // Windows paths contain ':' (C:\data), and there is no container-side path to map to.
    let (host, ctr) = if cfg!(windows) {
        (rest, String::new())
    } else {
        let (h, c) = rest.rsplit_once(':').with_context(|| format!("volume {s:?}: want HOST:CONTAINER[:ro]"))?;
        if !c.starts_with('/') {
            bail!("volume {s:?}: container path must be absolute");
        }
        (h, c.to_string())
    };
    let host = std::fs::canonicalize(host).with_context(|| format!("volume host path {host}"))?;
    Ok(Volume { host, ctr, ro })
}

/// A `forge run -v` argument: a volume named without a `/` belongs to the project `name`, as in a services file.
fn run_volume(name: &str, v: &str) -> Result<Volume> {
    #[cfg(target_os = "linux")]
    if orch::named_volume(v)?.is_some_and(|(_, ctr)| ctr.starts_with('/')) {
        orch::manage::check_name(name)?; // it becomes a directory
        return parse_volume(&orch::volume_arg(name, v)?);
    }
    let _ = name;
    parse_volume(v)
}

/// A published port: host address, container port, and UDP (`/udp` at the end) rather than TCP.
fn parse_port(s: &str) -> Result<(SocketAddr, u16, bool)> {
    let bad = || format!("port {s:?}: want [IP:]HOST_PORT:CONTAINER_PORT[/udp]");
    let (s, udp) = match s.rsplit_once('/') {
        None => (s, false),
        Some((p, "tcp")) => (p, false),
        Some((p, "udp")) => (p, true),
        Some(_) => bail!(bad()),
    };
    let (host, ctr) = s.rsplit_once(':').with_context(bad)?;
    let ctr: u16 = ctr.parse().with_context(bad)?;
    // Like docker: a bare host port listens on all interfaces.
    let host: SocketAddr = match host.parse::<u16>() {
        Ok(p) => ([0, 0, 0, 0], p).into(),
        Err(_) => host.parse().with_context(bad)?,
    };
    Ok((host, ctr, udp))
}

/// Where a parent `forge` puts the value of `-e KEY`. Not under KEY itself: a service's PATH or LD_PRELOAD is not for forge.
const ENV_PREFIX: &str = "FORGE_RUN_ENV_";

/// Give a `forge run` child these variables for its container, with only their names on the command line, which every local user can read.
#[cfg(target_os = "linux")]
fn pass_env<'a>(cmd: &mut std::process::Command, env: impl IntoIterator<Item = (&'a str, &'a str)>) {
    for (k, v) in env.into_iter().filter(|(k, _)| !k.is_empty()) {
        cmd.arg(format!("--env={k}")).env(format!("{ENV_PREFIX}{k}"), v);
    }
}

/// `-e KEY=VALUE` as it is; `-e KEY` with the value that [`pass_env`] or else the user's environment has for it, if any.
fn env_arg(e: String) -> Result<Option<String>> {
    if e.contains('=') {
        return Ok(Some(e));
    }
    let Some(v) = std::env::var_os(format!("{ENV_PREFIX}{e}")).or_else(|| std::env::var_os(&e)) else { return Ok(None) };
    let v = v.into_string().ok().with_context(|| format!("-e {e}: its value is not UTF-8"))?;
    Ok(Some(format!("{e}={v}")))
}

/// This program, to start more of it. If an upgrade has replaced its file, still the version that runs: its processes
/// and what they keep in the state file then fit together until the project is next started.
#[cfg(target_os = "linux")]
fn exe() -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let file = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
    let me = Path::new("/proc/self/exe");
    // By its own path when that still leads here, so that its processes are called `forge` in `ps`.
    std::env::current_exe().ok().filter(|p| file(p) == file(me)).unwrap_or_else(|| me.into())
}

/// Set by commands that go on whether or not anyone reads what they print. What others print to stdout is their result.
static GOES_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Print a line to `to`, which is file descriptor `fd`.
fn say(mut to: impl std::io::Write, fd: i32, line: std::fmt::Arguments) {
    let Err(e) = to.write_fmt(format_args!("{line}\n")) else { return };
    if fd == 1 && !GOES_ON.load(std::sync::atomic::Ordering::Relaxed) {
        panic!("failed printing to stdout: {e}");
    }
    #[cfg(target_os = "linux")]
    if e.kind() == std::io::ErrorKind::BrokenPipe
        && let Ok(null) = std::fs::File::options().write(true).open("/dev/null")
    {
        // As if detached: a command that inherits a closed pipe, such as a build step, would die of its first line.
        unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), fd) };
    }
}

/// What a live `forge run` process was started with: its image (or rootfs dir) and `-v` arguments, named volumes as their host directory.
#[cfg(target_os = "linux")]
fn run_args(pid: u32) -> Option<(String, Vec<String>)> {
    let argv = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv = argv.strip_suffix(b"\0")?.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned());
    match Cli::try_parse_from(argv).ok()?.cmd {
        Cmd::Run { name, target, volumes, .. } => {
            Some((target, volumes.into_iter().map(|v| orch::resolve_volume(&name, &v).ok().flatten().map_or(v, |(_, arg)| arg)).collect()))
        }
        _ => None,
    }
}

/// Does this command line need the Linux forge? On Windows only `run` of a folder, `build` without a Dockerfile
/// and `cache serve` don't.
#[cfg(windows)]
pub fn needs_linux() -> bool {
    match Cli::parse().cmd {
        Cmd::Run { target, .. } => !Path::new(&target).is_dir(),
        Cmd::Build { dir, .. } => build::uses_dockerfile(&dir),
        Cmd::Cache { cmd: CacheCmd::Serve { .. } } => false,
        _ => true,
    }
}

/// The whole command line program. A library so that the Windows desktop app can contain it.
pub fn main() -> Result<()> {
    let cmd = Cli::parse().cmd;
    let goes_on = matches!(cmd, Cmd::Up { .. } | Cmd::Dev { .. } | Cmd::Agent { .. } | Cmd::Cluster { cmd: ClusterCmd::Up(_) } | Cmd::BuildService { .. });
    GOES_ON.store(goes_on, std::sync::atomic::Ordering::Relaxed);
    let (name, volumes, publish, env, cap_add, pids, net, target, cmd) = match cmd {
        #[cfg(target_os = "linux")]
        Cmd::Run { detach: true, name, volumes, publish, env, target, cmd, .. } => {
            return orch::manage::run_detached(&name, orch::manage::App { image: target, ports: publish, volumes, env, cmd });
        }
        #[cfg(not(target_os = "linux"))]
        Cmd::Run { detach: true, .. } => bail!("run -d is Linux only"),
        Cmd::Run { detach: false, name, volumes, publish, env, cap_add, pids, net, ip, target, cmd } => (name, volumes, publish, env, cap_add, pids, net.map(|n| (n, ip)), target, cmd),
        #[cfg(target_os = "linux")]
        Cmd::Up { file, detach, keep } => {
            return match (detach, keep) {
                (true, _) => orch::up_detached(&file),
                (_, true) => orch::keep(&file),
                _ => orch::up(&file),
            };
        }
        #[cfg(target_os = "linux")]
        Cmd::Enable { file } => return orch::enable(&file),
        #[cfg(target_os = "linux")]
        Cmd::Disable { file } => return orch::disable(&file),
        #[cfg(target_os = "linux")]
        Cmd::Ps { file, json } => return if json { orch::ps_json() } else { orch::ps(&file) },
        #[cfg(target_os = "linux")]
        Cmd::Logs { file, lines, replica } => {
            print!("{}", orch::logs(&file, replica.as_deref(), lines)?);
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Cmd::Images => {
            println!("{}", image::list::images()?);
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Cmd::Rmi { image } => return image::list::remove(&image),
        #[cfg(target_os = "linux")]
        Cmd::Search { term } => {
            println!("{}", image::list::search(&term)?);
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Cmd::Volumes => {
            println!("{}", orch::inspect::volumes()?);
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Cmd::VolumeRm { volume } => return orch::inspect::volume_rm(&volume),
        #[cfg(target_os = "linux")]
        Cmd::Stats => {
            println!("{}", orch::inspect::stats());
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Cmd::Apply { file } => return orch::manage::apply(&file),
        #[cfg(target_os = "linux")]
        Cmd::Scale { file, service, replicas } => return orch::manage::scale(&file, &service, replicas),
        #[cfg(target_os = "linux")]
        Cmd::Restart { file, replica } => return orch::manage::restart(&file, &replica),
        #[cfg(target_os = "linux")]
        Cmd::Create { name, image, publish, volumes, env, cmd } => {
            let file = orch::manage::create(&name, &orch::manage::App { image, ports: publish, volumes, env, cmd })?;
            println!("{}", file.display());
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Cmd::Rm { name } => return orch::manage::remove(&name),
        #[cfg(target_os = "linux")]
        Cmd::Files { file, replica, volume, cat, write, rm, path } => {
            let mounts = match (&replica, &volume) {
                (Some(r), _) => orch::inspect::enter_replica(&file, r)?,
                (_, Some(v)) => {
                    orch::inspect::enter_volume(v)?;
                    String::new()
                }
                _ => unreachable!("clap requires one"),
            };
            return match (cat, write, rm) {
                (true, ..) => orch::inspect::cat(&path),
                (_, true, _) => orch::inspect::write(&path),
                (.., true) => orch::inspect::delete(&path, &mounts),
                _ => {
                    println!("{}", orch::inspect::list(&path)?);
                    Ok(())
                }
            };
        }
        #[cfg(not(target_os = "linux"))]
        Cmd::Images | Cmd::Rmi { .. } | Cmd::Search { .. } | Cmd::Volumes | Cmd::VolumeRm { .. } | Cmd::Stats | Cmd::Files { .. }
        | Cmd::Apply { .. } | Cmd::Scale { .. } | Cmd::Restart { .. } | Cmd::Create { .. } | Cmd::Rm { .. }
        | Cmd::Enable { .. } | Cmd::Disable { .. } | Cmd::Up { .. } | Cmd::Ps { .. } | Cmd::Logs { .. } | Cmd::Down { .. } => {
            // One text for all: the app polls two of these and shows an error again when it changes.
            bail!("this command is Linux only for now")
        }
        #[cfg(target_os = "linux")]
        Cmd::Down { file, volumes } => return orch::down(&file, volumes),
        #[cfg(target_os = "linux")]
        Cmd::Agent { listen, token_file, insecure_http, name, cpus, memory_mb } => return orch::agent(listen, &token_file, insecure_http, name, cpus, memory_mb),
        #[cfg(target_os = "linux")]
        Cmd::Cluster { cmd: ClusterCmd::Up(a) } => return orch::cluster::up(&a.file, &a.nodes),
        #[cfg(target_os = "linux")]
        Cmd::Cluster { cmd: ClusterCmd::Ps(a) } => return orch::cluster::ps(&a.file, &a.nodes),
        #[cfg(target_os = "linux")]
        Cmd::Cluster { cmd: ClusterCmd::Down(a) } => return orch::cluster::down(&a.file, &a.nodes),
        #[cfg(not(target_os = "linux"))]
        Cmd::Agent { .. } | Cmd::Cluster { .. } => bail!("agent/cluster are Linux only for now"),
        Cmd::Unshare { cmd } => {
            #[cfg(target_os = "linux")]
            return linux::unshare_exec(&cmd).map(|_| ());
            #[cfg(not(target_os = "linux"))]
            bail!("unshare is Linux only ({cmd:?})");
        }
        Cmd::K8s { cmd } => return k8s::run(cmd),
        Cmd::Build { dir, jobs, remote_cache, remote_exec, tag, target, no_cache, build_args } => {
            return build::run(&dir, jobs, remote_cache, remote_exec, build::DockerArgs { tag, target, no_cache, args: build_args });
        }
        #[cfg(target_os = "linux")]
        Cmd::BuildService { dir } => {
            // What the build prints goes to stderr: stdout has the result.
            let mut out = std::fs::File::from(std::os::fd::AsFd::as_fd(&std::io::stdout()).try_clone_to_owned()?);
            nix::errno::Errno::result(unsafe { libc::dup2(2, 1) })?;
            let (target, digest) = build::service(&dir)?;
            return Ok(std::io::Write::write_all(&mut out, format!("{target}\n{digest}\n").as_bytes())?);
        }
        #[cfg(not(target_os = "linux"))]
        Cmd::BuildService { .. } => bail!("build-service is Linux only"),
        Cmd::BuildStep => {
            #[cfg(target_os = "linux")]
            return build::step::main();
            #[cfg(not(target_os = "linux"))]
            bail!("build-step is Linux only");
        }
        Cmd::Cache { cmd: CacheCmd::Prune } => {
            #[cfg(target_os = "linux")]
            return build::prune();
            #[cfg(not(target_os = "linux"))]
            bail!("cache prune is Linux only for now");
        }
        Cmd::Cache { cmd: CacheCmd::Serve { listen, dir, token_file, max_size_mb, exec } } => {
            return build::serve(&listen, &dir, token_file.as_deref(), max_size_mb, exec);
        }
        Cmd::Net { keep } => {
            #[cfg(target_os = "linux")]
            return linux::net_holder(keep);
            #[cfg(not(target_os = "linux"))]
            let _ = keep;
            #[cfg(not(target_os = "linux"))]
            bail!("net is Linux only");
        }
        Cmd::VmAgent => {
            #[cfg(target_os = "linux")]
            return vm::agent();
            #[cfg(not(target_os = "linux"))]
            bail!("vm-agent is Linux only");
        }
        Cmd::Pull { image } => {
            #[cfg(target_os = "linux")]
            return image::get(&image, true).map(|_| ());
            #[cfg(not(target_os = "linux"))]
            bail!("pull: images need the Linux VM backend, not built yet ({image})");
        }
        Cmd::Push { file, service, args } => {
            #[cfg(target_os = "linux")]
            return image::push::run(&file, service.as_deref(), &args);
            #[cfg(not(target_os = "linux"))]
            bail!("push is Linux only for now ({}, {service:?}, {args:?})", file.display());
        }
        Cmd::Dev { file, only, debug } => {
            #[cfg(target_os = "linux")]
            return dev::run(&file, only.as_deref(), debug.as_deref());
            #[cfg(not(target_os = "linux"))]
            bail!("dev is not supported on this OS yet ({}, {only:?}, {debug:?})", file.display());
        }
        #[cfg(feature = "cri")]
        Cmd::Cri { listen, launch } => {
            #[cfg(target_os = "linux")]
            return cri::main(listen, launch);
            #[cfg(not(target_os = "linux"))]
            bail!("cri is Linux only ({listen:?}, {launch:?})");
        }
        Cmd::Mcp { allow_host_paths } => {
            #[cfg(target_os = "linux")]
            return mcp::serve(allow_host_paths);
            #[cfg(not(target_os = "linux"))]
            bail!("mcp is Linux only for now ({allow_host_paths})");
        }
        Cmd::Exec { file, service, cmd } => {
            #[cfg(target_os = "linux")]
            std::process::exit(dev::exec(&service, file.map(|f| orch::inspect::replica_pid(&f, &service)).transpose()?, &cmd)?);
            #[cfg(not(target_os = "linux"))]
            bail!("exec is Linux only ({file:?} {service} {cmd:?})");
        }
    };
    let volumes = volumes.iter().map(|v| run_volume(&name, v)).collect::<Result<Vec<_>>>()?;
    let ports = publish.iter().map(|p| parse_port(p)).collect::<Result<Vec<_>>>()?;

    let mut spec = RunSpec {
        name,
        root: PathBuf::new(),
        cmd,
        // Windows containers inherit forge's environment instead.
        env: if cfg!(windows) { vec![] } else { vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(), "HOME=/root".into()] },
        workdir: "/".into(),
        user: String::new(),
        caps: caps::with(&cap_add)?,
        pids,
        volumes,
        ports,
        net,
        scratch: None,
        keep_scratch: false,
    };
    if Path::new(&target).is_dir() {
        spec.root = std::fs::canonicalize(&target)?;
    } else {
        #[cfg(target_os = "linux")]
        {
            let img = image::get(&target, false)?;
            spec.root = img.rootfs;
            if !img.env.is_empty() {
                spec.env = img.env;
            }
            spec.workdir = img.workdir;
            spec.user = img.user;
            let args = if spec.cmd.is_empty() { img.cmd } else { std::mem::take(&mut spec.cmd) };
            spec.cmd = img.entrypoint.into_iter().chain(args).collect();
            // Replicas restart through here too, so a killed one's overlay goes at its restart.
            image::list::sweep_containers();
            spec.scratch = Some(image::data_dir().join("containers").join(format!("{}-{}", spec.name, std::process::id())));
        }
        #[cfg(not(target_os = "linux"))]
        bail!("{target}: not a directory (OCI images need the Linux VM backend, not built yet)");
    }
    if spec.cmd.is_empty() {
        bail!("no command given and the image has none");
    }
    for e in env {
        spec.env.extend(env_arg(e)?);
    }
    if let Ok(term) = std::env::var("TERM") {
        spec.env.push(format!("TERM={term}"));
    }

    #[cfg(target_os = "linux")]
    let code = linux::run(&spec)?;
    #[cfg(windows)]
    let code = win_native::run(&spec)?;
    #[cfg(not(any(target_os = "linux", windows)))]
    let code: i32 = bail!("unsupported OS");

    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ports() {
        assert_eq!(parse_port("8080:80").unwrap(), (([0, 0, 0, 0], 8080).into(), 80, false));
        assert_eq!(parse_port("127.0.0.1:8080:80/tcp").unwrap(), (([127, 0, 0, 1], 8080).into(), 80, false));
        assert_eq!(parse_port("5353:53/udp").unwrap(), (([0, 0, 0, 0], 5353).into(), 53, true));
        assert!(parse_port("5353:53/sctp").is_err());
        assert!(parse_port("8080").is_err());
        assert!(parse_port("x:80").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn passes_env_off_the_command_line() {
        let mut cmd = std::process::Command::new("forge");
        pass_env(&mut cmd, [("DB_PASSWORD", "s3cret"), ("LD_PRELOAD", "/x.so"), ("", "y")]);
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["--env=DB_PASSWORD", "--env=LD_PRELOAD"]);
        let env: Vec<_> = cmd.get_envs().map(|(k, v)| (k.to_str().unwrap(), v.unwrap().to_str().unwrap())).collect();
        assert_eq!(env, [("FORGE_RUN_ENV_DB_PASSWORD", "s3cret"), ("FORGE_RUN_ENV_LD_PRELOAD", "/x.so")]);
        assert_eq!(env_arg("A=b=c".into()).unwrap().as_deref(), Some("A=b=c"));
        assert_eq!(env_arg("FORGE_TEST_UNSET".into()).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn parses_volumes() {
        let v = parse_volume("/tmp:/data:ro").unwrap();
        assert_eq!((v.ctr.as_str(), v.ro), ("/data", true));
        assert!(!parse_volume("/tmp:/data").unwrap().ro);
        assert!(parse_volume("/tmp:data").is_err());
        assert!(parse_volume("/tmp").is_err());
    }
}
