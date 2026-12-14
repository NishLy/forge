use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod image;
#[cfg(target_os = "linux")]
mod linux;
mod config;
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
        /// A local rootfs directory, or (Linux) an OCI image reference such as `alpine` or `ghcr.io/org/app:tag`.
        target: String,
        /// Command and arguments; for images this replaces the image's CMD (ENTRYPOINT is kept).
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Download (or refresh) an OCI image. Linux only for now.
    Pull { image: String },
    /// Run a host command as root of fastcon's user namespace (e.g. `rm -rf` image files owned by subuids). Linux only.
    Unshare {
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
    pub volumes: Vec<Volume>,
    pub ports: Vec<(SocketAddr, u16)>,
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
    let (name, volumes, publish, env, target, cmd) = match Cli::parse().cmd {
        Cmd::Run { name, volumes, publish, env, target, cmd } => (name, volumes, publish, env, target, cmd),
        #[cfg(target_os = "linux")]
        Cmd::Up { file } => return orch::up(&file),
        #[cfg(target_os = "linux")]
        Cmd::Ps { file } => return orch::ps(&file),
        #[cfg(target_os = "linux")]
        Cmd::Down { file, volumes } => return orch::down(&file, volumes),
        #[cfg(not(target_os = "linux"))]
        Cmd::Up { .. } | Cmd::Ps { .. } | Cmd::Down { .. } => bail!("up/ps/down are Linux only for now"),
        Cmd::Unshare { cmd } => {
            #[cfg(target_os = "linux")]
            return linux::unshare_exec(&cmd).map(|_| ());
            #[cfg(not(target_os = "linux"))]
            bail!("unshare is Linux only ({cmd:?})");
        }
        Cmd::Pull { image } => {
            #[cfg(target_os = "linux")]
            return image::get(&image, true).map(|_| ());
            #[cfg(not(target_os = "linux"))]
            bail!("pull: images need the Linux VM backend, not built yet ({image})");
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
        volumes,
        ports,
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
