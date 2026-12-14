//! Local orchestration without a daemon: `fastcon up` is the foreground controller; `ps` and `down`
//! work from other shells through the state file it keeps in `$XDG_DATA_HOME/fastcon/orch/<project>/`.

mod health;
mod plan;
mod up;

use crate::image::data_dir;
use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use up::up;

/// What `up` writes after every reconcile pass: the desired state and every replica it owns.
#[derive(Serialize, Deserialize, Default)]
struct State {
    controller: u32,
    file: PathBuf,
    /// service -> (wanted replicas, spec hash)
    desired: BTreeMap<String, (u32, String)>,
    replicas: Vec<ReplicaState>,
}

#[derive(Serialize, Deserialize)]
struct ReplicaState {
    name: String,
    service: String,
    pid: u32,
    spec: String,
    health: String,
    ports: Vec<String>,
    cgroup: Option<PathBuf>,
}

/// Project name and directory, like compose: the services file's directory name.
pub fn project(file: &Path) -> Result<(PathBuf, String)> {
    let dir = std::path::absolute(file)?.parent().context("services file has no directory")?.to_path_buf();
    let dir = dir.canonicalize().unwrap_or(dir);
    let name = dir.file_name().map(|n| n.to_string_lossy().replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_"));
    Ok((dir, name.unwrap_or_else(|| "root".into())))
}

fn state_dir(project: &str) -> PathBuf {
    data_dir().join("orch").join(project)
}

fn volumes_dir(project: &str) -> PathBuf {
    data_dir().join("volumes").join(project)
}

fn read_state(project: &str) -> Option<State> {
    serde_json::from_slice(&fs::read(state_dir(project).join("state.json")).ok()?).ok()
}

/// Is `pid` still the process we recorded? Its argv must contain `marker`, so a reused pid is never signalled.
fn alive(pid: u32, marker: &str) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == marker.as_bytes()))
}

/// `name:/ctr[:ro]` -> the volume name and the rest; a host path (anything with a slash, `.` or `..`) -> None.
/// The `-v` argument for a services-file volume: a named volume becomes the project's volume dir
/// (created on first use, kept across runs); anything else passes through.
pub fn volume_arg(project: &str, v: &str) -> Result<String> {
    Ok(match named_volume(v)? {
        Some((vol, rest)) => {
            let host = volumes_dir(project).join(vol);
            fs::create_dir_all(&host).with_context(|| format!("volume {}", host.display()))?;
            format!("{}:{rest}", host.display())
        }
        None => v.to_string(),
    })
}

/// A project network: a `fastcon net` holder child (killed on drop) and the hosts file every container
/// mounts as /etc/hosts, so services reach each other by name.
pub struct Net {
    holder: std::process::Child,
    hosts: PathBuf,
    written: String,
}

impl Net {
    /// `kind` keeps `dev`'s and `up`'s hosts files apart in the project's state dir.
    pub fn start(project: &str, kind: &str) -> Result<Net> {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let mut holder = std::process::Command::new(std::env::current_exe()?)
            .arg("net")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .process_group(0) // Ctrl-C is ours to handle; the network goes last
            .spawn()
            .context("start network holder")?;
        let mut line = String::new();
        std::io::BufReader::new(holder.stdout.take().context("holder stdout")?).read_line(&mut line)?;
        let dir = state_dir(project);
        fs::create_dir_all(&dir)?;
        let mut net = Net { holder, hosts: dir.join(format!("{kind}.hosts")), written: "-".into() };
        if line.trim() != "ready" {
            bail!("network holder failed (see its error above)");
        }
        net.set_hosts(&[])?;
        Ok(net)
    }

    /// `run` arguments that put a container on the network at `addr`, with the shared hosts file.
    pub fn args(&self, addr: Ipv4Addr) -> Vec<String> {
        let id = self.holder.id().to_string();
        vec!["--net".into(), id, "--ip".into(), addr.to_string(), "-v".into(), format!("{}:/etc/hosts:ro", self.hosts.display())]
    }

    /// Rewrite the hosts file when its entries change. In place: containers bind-mount this inode.
    // shortcut: a lookup that lands mid-write can see a short file; write to a mounted dir + rename if that bites.
    pub fn set_hosts(&mut self, entries: &[(String, Ipv4Addr)]) -> Result<()> {
        let mut text = String::from("127.0.0.1\tlocalhost\n::1\tlocalhost\n");
        for (name, addr) in entries {
            text.push_str(&format!("{addr}\t{name}\n"));
        }
        if text != self.written {
            fs::write(&self.hosts, &text).with_context(|| format!("write {}", self.hosts.display()))?;
            self.written = text;
        }
        Ok(())
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        let _ = self.holder.kill();
        let _ = self.holder.wait();
        let _ = fs::remove_file(&self.hosts);
    }
}

/// Host number `n` (2..=65534) of the project network 10.88.0.0/16; .0.1 is the bridge.
pub fn net_addr(n: u32) -> Result<Ipv4Addr> {
    if !(2..=65534).contains(&n) {
        bail!("project network is full (host number {n})");
    }
    Ok(Ipv4Addr::from(0x0a58_0000 | n))
}

fn named_volume(v: &str) -> Result<Option<(&str, &str)>> {
    let Some((src, rest)) = v.split_once(':') else { return Ok(None) };
    if src.contains('/') || src == "." || src == ".." {
        return Ok(None);
    }
    if src.is_empty() || !src.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        bail!("volume {v:?}: bad volume name {src:?}");
    }
    Ok(Some((src, rest)))
}

pub fn ps(file: &Path) -> Result<()> {
    let (_, project) = project(file)?;
    let Some(st) = read_state(&project) else {
        println!("project {project}: not running");
        return Ok(());
    };
    let up = if alive(st.controller, "up") { "running" } else { "gone" };
    println!("project {project}: controller pid {} {up} ({})", st.controller, st.file.display());
    println!("{:<12} {:>4} {:<14} {:>8} {:<10} {:<18} PORTS", "SERVICE", "WANT", "REPLICA", "PID", "STATE", "SPEC");
    for r in &st.replicas {
        let (want, spec) = st.desired.get(&r.service).cloned().unwrap_or((0, String::new()));
        let state = if alive(r.pid, &r.name) { r.health.as_str() } else { "dead" };
        let old = if spec == r.spec { "" } else { " (old)" };
        println!("{:<12} {want:>4} {:<14} {:>8} {state:<10} {:<18} {}", r.service, r.name, r.pid, format!("{}{old}", r.spec), r.ports.join(","));
    }
    Ok(())
}

pub fn down(file: &Path, volumes: bool) -> Result<()> {
    let (_, project) = project(file)?;
    if let Some(st) = read_state(&project) {
        // The controller stops its replicas in reverse dependency order; then catch anything it left.
        if alive(st.controller, "up") {
            let _ = kill(Pid::from_raw(st.controller as i32), Signal::SIGTERM);
            wait_gone(&[(st.controller, "up")], Duration::from_secs(60));
        }
        let left: Vec<(u32, &str)> = st.replicas.iter().map(|r| (r.pid, r.name.as_str())).filter(|(p, n)| alive(*p, n)).collect();
        for (pid, _) in &left {
            let _ = kill(Pid::from_raw(*pid as i32), Signal::SIGTERM);
        }
        if !wait_gone(&left, Duration::from_secs(10)) {
            for (pid, n) in &left {
                if alive(*pid, n) {
                    let _ = kill(Pid::from_raw(*pid as i32), Signal::SIGKILL);
                }
            }
            wait_gone(&left, Duration::from_secs(5));
        }
        for cg in st.replicas.iter().filter_map(|r| r.cgroup.as_ref()) {
            let _ = fs::remove_dir(cg);
        }
    }
    let dir = state_dir(&project);
    if dir.exists() {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    let vols = volumes_dir(&project);
    if volumes && vols.exists() {
        // Volume files belong to subuids, so only root of the user namespace can delete them.
        let ok = std::process::Command::new(std::env::current_exe()?).args(["unshare", "--", "rm", "-rf"]).arg(&vols).status()?.success();
        if !ok {
            bail!("could not delete {}", vols.display());
        }
    }
    println!("project {project}: down{}", if volumes { ", volumes deleted" } else { "" });
    Ok(())
}

/// Poll until none of `procs` is alive; false on timeout.
fn wait_gone(procs: &[(u32, &str)], timeout: Duration) -> bool {
    let start = Instant::now();
    while procs.iter().any(|(p, n)| alive(*p, n)) {
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_named_volumes() {
        let nv = |v| super::named_volume(v).unwrap();
        assert_eq!(nv("pgdata:/var/lib/postgresql/data"), Some(("pgdata", "/var/lib/postgresql/data")));
        assert_eq!(nv("cache_1:/c:ro"), Some(("cache_1", "/c:ro")));
        assert_eq!(nv("./data:/data"), None);
        assert_eq!(nv("/srv/x:/x"), None);
        assert_eq!(nv(".:/app"), None);
        assert_eq!(nv("plain"), None);
        assert!(super::named_volume(":/x").is_err());
        assert!(super::named_volume("a b:/x").is_err());
    }

    #[test]
    fn numbers_network_addresses() {
        assert_eq!(super::net_addr(2).unwrap().to_string(), "10.88.0.2");
        assert_eq!(super::net_addr(258).unwrap().to_string(), "10.88.1.2");
        assert!(super::net_addr(1).is_err() && super::net_addr(65535).is_err());
    }

    #[test]
    fn alive_checks_the_marker() {
        let me = std::process::id();
        assert!(!super::alive(me, "no-such-arg-in-test-argv"));
        assert!(!super::alive(u32::MAX, "x"));
    }
}
