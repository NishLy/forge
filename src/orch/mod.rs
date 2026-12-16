//! Local orchestration without a daemon: `forge up` is the foreground controller; `ps` and `down`
//! work from other shells through the state file it keeps in `$XDG_DATA_HOME/forge/orch/<project>/`.

mod agent;
mod autoscale;
mod boot;
mod check;
pub mod cluster;
mod detach;
mod health;
mod keep;
pub mod inspect;
pub mod manage;
mod net;
mod plan;
mod up;

use crate::image::data_dir;
use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use net::{Member, Net, Policy, net_addr};
pub use agent::agent;
pub use boot::{disable, enable};
pub use keep::keep;
pub use detach::{MAX_OUTPUT, cut, logs, spawn_up, tail, up_detached};
pub use up::up;

/// What `up` writes after every reconcile pass: the desired state and every replica it owns.
#[derive(Serialize, Deserialize, Default)]
struct State {
    controller: u32,
    /// The process that starts a new controller if this one dies.
    #[serde(default)]
    keeper: Option<u32>,
    /// The network holder's and pasta's pids, for that new one.
    #[serde(default)]
    net: Option<(u32, Option<u32>)>,
    file: PathBuf,
    /// service -> (wanted replicas, spec hash)
    desired: BTreeMap<String, (u32, String)>,
    replicas: Vec<ReplicaState>,
    /// Services whose replicas keep ending, until they run well again.
    #[serde(default)]
    failing: BTreeMap<String, Failing>,
    /// Services whose rollout was aborted: the file's spec isn't tried again.
    #[serde(default)]
    aborted: BTreeMap<String, Aborted>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Aborted {
    /// Hash of the spec that failed.
    hash: u64,
    /// Hash and spec of what runs instead.
    good: (u64, up::Spec),
}

#[derive(Serialize, Deserialize, Clone)]
struct Failing {
    /// Failures in a row.
    count: u32,
    /// How the last replica ended.
    reason: String,
    /// The last line it printed, if it printed any.
    output: String,
    /// Unix time of the next start.
    retry_at: u64,
}

/// So many failures in a row are a crash loop: waiting alone probably won't help.
const CRASH_LOOP: u32 = 5;

impl Failing {
    fn is_loop(&self) -> bool {
        self.count >= CRASH_LOOP
    }

    fn describe(&self) -> String {
        let what = if self.is_loop() { "crash loop" } else { "failing" };
        let output = if self.output.is_empty() { String::new() } else { format!(", last output: {}", self.output) };
        format!("{what}: failed {}x in a row, last: {}{output}", self.count, self.reason)
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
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
    /// What a new controller needs to take it over.
    #[serde(default)]
    own: Option<Own>,
}

#[derive(Serialize, Deserialize)]
struct Own {
    spec: up::Spec,
    ports: Vec<u16>,
    addr: std::net::Ipv4Addr,
    resolved: net::Resolved,
}

impl State {
    /// A replica's state now (`dead` if its process is gone), and whether its spec is no longer the desired one.
    fn status<'a>(&self, r: &'a ReplicaState) -> (&'a str, bool) {
        let state = if alive(r.pid, &r.name) { r.health.as_str() } else { "dead" };
        (state, self.desired.get(&r.service).is_none_or(|d| d.1 != r.spec))
    }
}

/// Project name and directory, like compose: the services file's directory name.
pub fn project(file: &Path) -> Result<(PathBuf, String)> {
    let dir = std::path::absolute(file)?.parent().context("services file has no directory")?.to_path_buf();
    let dir = dir.canonicalize().unwrap_or(dir);
    let name = dir.file_name().map(|n| n.to_string_lossy().replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_"));
    Ok((dir, name.unwrap_or_else(|| "root".into())))
}

pub fn state_dir(project: &str) -> PathBuf {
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

pub fn named_volume(v: &str) -> Result<Option<(&str, &str)>> {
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
        let want = st.desired.get(&r.service).map_or(0, |d| d.0);
        let (state, old) = st.status(r);
        let old = if old { " (old)" } else { "" };
        println!("{:<12} {want:>4} {:<14} {:>8} {state:<10} {:<18} {}", r.service, r.name, r.pid, format!("{}{old}", r.spec), r.ports.join(","));
    }
    for (service, f) in &st.failing {
        let next = match f.retry_at.saturating_sub(unix_now()) {
            0 => String::new(),
            s => format!("; next start in {s}s"),
        };
        println!("{service}: {}{next}", f.describe());
    }
    Ok(())
}

/// Every project with a state file, as a JSON array.
pub fn ps_json() -> Result<()> {
    let dir = data_dir().join("orch");
    let mut projects = vec![];
    if dir.exists() {
        for e in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            projects.push(e?.file_name().to_string_lossy().into_owned());
        }
    }
    projects.sort();
    let apps = manage::apps();
    let mut list: Vec<_> = projects.iter().filter_map(|p| Some(project_json(p, &read_state(p)?))).collect();
    // Stopped projects leave no state, but forge owns the files of these, so it can still list them.
    let stopped = apps.iter().filter(|(n, _)| read_state(n).is_none());
    list.extend(stopped.map(|(n, f)| project_json(n, &State { file: f.clone(), ..State::default() })));
    for p in &mut list {
        p["created"] = apps.iter().any(|(n, f)| p["project"] == **n && p["file"] == *f.to_string_lossy()).into();
    }
    println!("{}", serde_json::to_string(&list)?);
    Ok(())
}

fn project_json(project: &str, st: &State) -> serde_json::Value {
    let replicas: Vec<_> = st
        .replicas
        .iter()
        .map(|r| {
            let (state, old) = st.status(r);
            let (image, mut volumes) = (state != "dead").then(|| crate::run_args(r.pid)).flatten().unzip();
            // Leave out the hosts and resolv.conf files forge mounts itself.
            let own = format!("{}/", state_dir(project).display());
            volumes.iter_mut().for_each(|v: &mut Vec<String>| v.retain(|v| !v.starts_with(&own)));
            json!({"service": r.service, "name": r.name, "pid": r.pid, "state": state, "old": old, "ports": r.ports, "image": image, "volumes": volumes})
        })
        .collect();
    let services: BTreeMap<&String, u32> = st.desired.iter().map(|(n, d)| (n, d.0)).collect();
    let failing: BTreeMap<_, _> =
        st.failing.iter().map(|(n, f)| (n, json!({"loop": f.is_loop(), "count": f.count, "reason": f.reason, "output": f.output, "retry_at": f.retry_at}))).collect();
    json!({"project": project, "file": st.file, "running": alive(st.controller, "up"), "services": services, "replicas": replicas, "failing": failing})
}

pub fn down(file: &Path, volumes: bool) -> Result<()> {
    let (_, project) = project(file)?;
    if let Some(st) = read_state(&project) {
        // The controller stops its replicas in reverse dependency order; then catch anything it left. Its keeper
        // passes the signal on, and starts no new one.
        let run: Vec<(u32, &str)> = st.keeper.iter().chain([&st.controller]).map(|p| (*p, "up")).filter(|(p, n)| alive(*p, n)).collect();
        if let Some((first, _)) = run.first() {
            let _ = kill(Pid::from_raw(*first as i32), Signal::SIGTERM);
            wait_gone(&run, Duration::from_secs(60));
        }
        stop_left(&st);
    }
    let dir = state_dir(&project);
    if dir.exists() {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    let vols = volumes_dir(&project);
    if volumes && vols.exists() {
        crate::image::list::remove_tree(&vols)?;
    }
    println!("project {project}: down{}", if volumes { ", volumes deleted" } else { "" });
    Ok(())
}

/// Stop what a controller that died left running: its replicas, then their network.
fn stop_left(st: &State) {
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
    let (holder, pasta) = st.net.unzip();
    for (pid, what) in [(pasta.flatten(), "pasta"), (holder, "net")] {
        if let Some(pid) = pid.filter(|p| alive(*p, what)) {
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
    }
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
    fn alive_checks_the_marker() {
        let me = std::process::id();
        assert!(!super::alive(me, "no-such-arg-in-test-argv"));
        assert!(!super::alive(u32::MAX, "x"));
    }
}
