use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod image;
#[cfg(target_os = "linux")]
mod linux;
mod build;
mod config;
#[cfg(target_os = "linux")]
mod dev;
#[cfg(target_os = "linux")]
mod orch;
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
    /// Run a command in a container.
    Run {
        /// Container hostname (Linux) / AppContainer profile name (Windows).
        #[arg(long, default_value = "fastcon")]
        name: String,
        /// Mount a host path: HOST:CONTAINER[:ro] on Linux, HOST[:ro] on Windows (grants access to that folder).
        #[arg(short, long = "volume")]
        volumes: Vec<String>,
        /// Forward a host TCP port into the container: [IP:]HOST_PORT:CONTAINER_PORT. Linux only.
        #[arg(short, long = "publish")]
        publish: Vec<String>,
        /// Set an environment variable: KEY=VALUE.
        #[arg(short, long = "env")]
        env: Vec<String>,
        /// Join the project network held by this `fastcon net` pid (used by `dev`/`up`). Linux only.
        #[arg(long, requires = "ip")]
        net: Option<u32>,
        /// This container's address on that network.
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
    Net,
    /// Download (or refresh) an OCI image. Linux only for now.
    Pull { image: String },
    /// Run a host command as root of fastcon's user namespace (e.g. `rm -rf` image files owned by subuids). Linux only.
    Unshare {
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Incrementally build a project (steps from fastcon.build.toml or detected Cargo/npm/Python/Go files).
    Build {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Steps to run at once (default: CPU count).
        #[arg(short, long)]
        jobs: Option<usize>,
        /// Shared HTTP cache in the bazel-remote layout, e.g. http://cache:8080. Linux only for now.
        #[arg(long)]
        remote_cache: Option<String>,
    },
    /// Run fastcon.toml's services in the foreground: dependency order, merged logs, hot reload. Linux only for now.
    Dev {
        #[arg(short, long, default_value = "fastcon.toml")]
        file: PathBuf,
        /// Show only this service's logs.
        #[arg(long)]
        only: Option<String>,
        /// Keep this service attached to the terminal, stdin included, e.g. for a debugger prompt.
        #[arg(long)]
        debug: Option<String>,
    },
    /// Run a command inside a service started by `fastcon dev`. Linux only.
    Exec {
        service: String,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Start the services in a fastcon.toml and keep them running, in the foreground, until Ctrl-C. Linux only.
    Up {
        #[arg(short, long, default_value = "fastcon.toml")]
        file: PathBuf,
    },
    /// Show the replicas of a project started with `fastcon up`. Linux only.
    Ps {
        #[arg(short, long, default_value = "fastcon.toml")]
        file: PathBuf,
    },
    /// Stop a project's replicas; named volumes are kept unless --volumes. Linux only.
    Down {
        #[arg(short, long, default_value = "fastcon.toml")]
        file: PathBuf,
        /// Also delete the project's named volumes.
        #[arg(long)]
        volumes: bool,
    },
    /// Run a node agent for `fastcon cluster`: an HTTP+JSON API that runs replicas on this machine. Linux only.
    Agent {
        /// Address to serve on, e.g. 10.0.0.5:7700; published replica ports bind to its IP.
        #[arg(long)]
        listen: SocketAddr,
        /// File holding the bearer token every request must carry.
        #[arg(long)]
        token_file: PathBuf,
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
    /// Run a fastcon.toml's services across node agents. Linux only.
    Cluster {
        #[command(subcommand)]
        cmd: ClusterCmd,
    },
}

#[derive(Subcommand)]
enum ClusterCmd {
    /// Start the services on the nodes and keep them running, in the foreground, until Ctrl-C.
    Up(ClusterArgs),
    /// Show the project's replicas on every node.
    Ps(ClusterArgs),
    /// Stop the project's replicas on every node; named volumes are kept.
    Down(ClusterArgs),
}

#[derive(clap::Args)]
struct ClusterArgs {
    #[arg(short, long, default_value = "fastcon.toml")]
    file: PathBuf,
    /// Agent addresses and token file.
    #[arg(long, default_value = "nodes.toml")]
    nodes: PathBuf,
}

pub struct Volume {
    pub host: PathBuf,
    pub ctr: String,
    pub ro: bool,
}

pub struct RunSpec {
    pub name: String,
    pub root: PathBuf,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    /// Run the command as this user (image `User` syntax: name or uid, optional `:group`); empty = root.
    pub user: String,
    pub volumes: Vec<Volume>,
    pub ports: Vec<(SocketAddr, u16)>,
    /// Project network to join: the holder's pid and our address on it.
    pub net: Option<(u32, std::net::Ipv4Addr)>,
    /// Images run on a throwaway overlay here (upper/work/merged), so the cached image stays clean.
    pub scratch: Option<PathBuf>,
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

fn parse_port(s: &str) -> Result<(SocketAddr, u16)> {
    let bad = || format!("port {s:?}: want [IP:]HOST_PORT:CONTAINER_PORT");
    let (host, ctr) = s.rsplit_once(':').with_context(bad)?;
    let ctr: u16 = ctr.parse().with_context(bad)?;
    // Like docker: a bare host port listens on all interfaces.
    let host: SocketAddr = match host.parse::<u16>() {
        Ok(p) => ([0, 0, 0, 0], p).into(),
        Err(_) => host.parse().with_context(bad)?,
    };
    Ok((host, ctr))
}

fn main() -> Result<()> {
    let (name, volumes, publish, env, net, target, cmd) = match Cli::parse().cmd {
        Cmd::Run { name, volumes, publish, env, net, ip, target, cmd } => (name, volumes, publish, env, net.zip(ip), target, cmd),
        #[cfg(target_os = "linux")]
        Cmd::Up { file } => return orch::up(&file),
        #[cfg(target_os = "linux")]
        Cmd::Ps { file } => return orch::ps(&file),
        #[cfg(target_os = "linux")]
        Cmd::Down { file, volumes } => return orch::down(&file, volumes),
        #[cfg(target_os = "linux")]
        Cmd::Agent { listen, token_file, name, cpus, memory_mb } => return orch::agent(listen, &token_file, name, cpus, memory_mb),
        #[cfg(target_os = "linux")]
        Cmd::Cluster { cmd: ClusterCmd::Up(a) } => return orch::cluster::up(&a.file, &a.nodes),
        #[cfg(target_os = "linux")]
        Cmd::Cluster { cmd: ClusterCmd::Ps(a) } => return orch::cluster::ps(&a.file, &a.nodes),
        #[cfg(target_os = "linux")]
        Cmd::Cluster { cmd: ClusterCmd::Down(a) } => return orch::cluster::down(&a.file, &a.nodes),
        #[cfg(not(target_os = "linux"))]
        Cmd::Agent { .. } | Cmd::Cluster { .. } => bail!("agent/cluster are Linux only for now"),
        #[cfg(not(target_os = "linux"))]
        Cmd::Up { .. } | Cmd::Ps { .. } | Cmd::Down { .. } => bail!("up/ps/down are Linux only for now"),
        Cmd::Unshare { cmd } => {
            #[cfg(target_os = "linux")]
            return linux::unshare_exec(&cmd).map(|_| ());
            #[cfg(not(target_os = "linux"))]
            bail!("unshare is Linux only ({cmd:?})");
        }
        Cmd::Build { dir, jobs, remote_cache } => return build::run(&dir, jobs, remote_cache),
        Cmd::Net => {
            #[cfg(target_os = "linux")]
            return linux::net_holder();
            #[cfg(not(target_os = "linux"))]
            bail!("net is Linux only");
        }
        Cmd::Pull { image } => {
            #[cfg(target_os = "linux")]
            return image::get(&image, true).map(|_| ());
            #[cfg(not(target_os = "linux"))]
            bail!("pull: images need the Linux VM backend, not built yet ({image})");
        }
        Cmd::Dev { file, only, debug } => {
            #[cfg(target_os = "linux")]
            return dev::run(&file, only.as_deref(), debug.as_deref());
            #[cfg(not(target_os = "linux"))]
            bail!("dev is not supported on this OS yet ({}, {only:?}, {debug:?})", file.display());
        }
        Cmd::Exec { service, cmd } => {
            #[cfg(target_os = "linux")]
            std::process::exit(dev::exec(&service, &cmd)?);
            #[cfg(not(target_os = "linux"))]
            bail!("exec is Linux only ({service} {cmd:?})");
        }
    };
    let volumes = volumes.iter().map(|v| parse_volume(v)).collect::<Result<Vec<_>>>()?;
    let ports = publish.iter().map(|p| parse_port(p)).collect::<Result<Vec<_>>>()?;

    let mut spec = RunSpec {
        name,
        root: PathBuf::new(),
        cmd,
        env: vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(), "HOME=/root".into()],
        workdir: "/".into(),
        user: String::new(),
        volumes,
        ports,
        net,
        scratch: None,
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
            spec.scratch = Some(image::data_dir().join("containers").join(format!("{}-{}", spec.name, std::process::id())));
        }
        #[cfg(not(target_os = "linux"))]
        bail!("{target}: not a directory (OCI images need the Linux VM backend, not built yet)");
    }
    if spec.cmd.is_empty() {
        bail!("no command given and the image has none");
    }
    spec.env.extend(env);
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
        assert_eq!(parse_port("8080:80").unwrap(), (([0, 0, 0, 0], 8080).into(), 80));
        assert_eq!(parse_port("127.0.0.1:8080:80").unwrap(), (([127, 0, 0, 1], 8080).into(), 80));
        assert!(parse_port("8080").is_err());
        assert!(parse_port("x:80").is_err());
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
