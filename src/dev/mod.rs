//! `forge dev`: run forge.toml's services in the foreground with hot reload and merged logs.
//! Each service is a child `forge run`, so the runtime is reused unchanged and nothing outlives us.

mod exec;
mod logs;
mod watch;

pub use exec::{app_env, app_pid, enter, exec};

use crate::config::Config;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

// shortcut: fixed waits for a container to come up / a port to answer / a service to stop; make them per-service settings when a slow service needs it.
const UP_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_millis(100);
/// Builds in a row because files change during each one.
const REBUILDS: usize = 3;

struct Dev<'a> {
    cfg: &'a Config,
    /// forge.toml's directory: relative volumes, build and watch paths resolve against it.
    base: PathBuf,
    /// Project name, as `forge up` derives it: named volumes are shared with `up`.
    project: String,
    /// Shared network: service `order[i]` is at host number i + 2, under its own name.
    net: crate::orch::Net,
    policies: BTreeMap<String, crate::orch::Policy>,
    order: Vec<&'a str>,
    running: BTreeMap<&'a str, Child>,
    /// What each `build` service's last build gave `forge run` to start.
    built: BTreeMap<String, String>,
    width: usize,
    only: Option<&'a str>,
    debug: Option<&'a str>,
}

pub fn run(file: &Path, only: Option<&str>, debug: Option<&str>) -> Result<()> {
    let cfg = Config::load(file)?;
    for name in only.iter().chain(&debug) {
        if !cfg.services.contains_key(*name) {
            bail!("no service {name} in {}", file.display());
        }
    }
    let base = std::fs::canonicalize(file)?.parent().context("forge.toml has no parent dir")?.to_path_buf();
    let order = cfg.start_order()?;
    let (dir, project) = crate::orch::project(file)?;
    crate::orch::claim(&dir, &project)?;
    let policies = cfg.services.iter().map(|(n, s)| Ok((n.clone(), crate::orch::Policy::of(s)?))).collect::<Result<_>>()?;
    let net = crate::orch::Net::start(&project, "dev")?;
    let mut dev = Dev {
        order,
        cfg: &cfg,
        base,
        project,
        net,
        policies,
        running: BTreeMap::new(),
        built: BTreeMap::new(),
        width: cfg.services.keys().map(|k| k.len()).max().unwrap_or(0),
        only,
        debug,
    };
    // Watching starts before the first build, so that an edit during it counts.
    let roots = dev.watch_roots()?;
    let mut watch = watch::Watch::new(&roots.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>())?;
    dev.prepare(&mut watch, &roots)?;

    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_stop as *const () as libc::sighandler_t) };
    }
    let res = dev.order.clone().into_iter().try_for_each(|n| dev.start(n));
    if res.is_ok() {
        // `prepare` took what the builds wrote, so anything seen now is an edit (e.g. one saved while services started).
        let mut pending = watch::Debounce::default();
        // What changed during the last restart, while one restart follows from another.
        let mut before: Vec<PathBuf> = vec![];
        while !STOP.load(Ordering::Relaxed) {
            let hit = services(&roots, &watch.changes(TICK));
            if !hit.is_empty() {
                before.clear();
                pending.add(hit, Instant::now());
            }
            if let Some(changed) = pending.take(Instant::now()) {
                let others = dev.restart(&changed, &mut watch, &roots);
                pending.add(others, Instant::now());
                // Saved while the containers restarted, or written by them. Those do it each time.
                let during = watch.drain();
                let (again, new): (Vec<_>, Vec<_>) = during.iter().cloned().partition(|p| before.contains(p));
                if let Some(p) = again.iter().find(|p| !services(&roots, std::slice::from_ref(p)).is_empty()) {
                    eprintln!("forge dev: {} changes at each restart, so its container seems to write it; save it again if that was you", p.display());
                }
                pending.add(services(&roots, &new), Instant::now());
                before = during;
            }
            dev.reap();
        }
    }
    eprintln!("forge dev: stopping");
    for n in dev.order.clone().into_iter().rev() {
        dev.stop(n);
    }
    // Ctrl-C during start-up is a normal way out, not an error.
    res.or_else(|e| if STOP.load(Ordering::Relaxed) { Ok(()) } else { Err(e) })
}

/// The services that watch any of these paths.
fn services(roots: &[(&str, PathBuf)], paths: &[PathBuf]) -> BTreeSet<String> {
    roots.iter().filter(|(_, r)| paths.iter().any(|p| watch::matches(r, p))).map(|(s, _)| s.to_string()).collect()
}

/// `changed` plus everything that depends on it, directly or not, in start order.
fn restart_set<'a>(cfg: &Config, order: &[&'a str], changed: &BTreeSet<String>) -> Vec<&'a str> {
    let mut hit: Vec<&str> = Vec::new();
    for &n in order {
        if changed.contains(n) || cfg.services[n].depends_on.iter().any(|d| hit.contains(&d.as_str())) {
            hit.push(n);
        }
    }
    hit
}

impl<'a> Dev<'a> {
    /// Pull images and run builds up front, so start-up time doesn't eat into health checks.
    fn prepare(&mut self, watch: &mut watch::Watch, roots: &[(&str, PathBuf)]) -> Result<()> {
        let order = self.order.clone();
        for img in order.iter().filter_map(|n| self.cfg.services[*n].image.as_ref()) {
            if !self.base.join(img).is_dir() {
                crate::image::get(img, false)?;
            }
        }
        self.build_all(order.iter().map(|n| n.to_string()).collect(), &order, watch, roots).1
    }

    /// Build `todo`, and again while files of the services in `set` change: an edit during a build may have missed it.
    /// What the build itself wrote only costs a look at the cache. Also returns the services outside `set` that changed.
    fn build_all(&mut self, mut todo: BTreeSet<String>, set: &[&str], watch: &mut watch::Watch, roots: &[(&str, PathBuf)]) -> (BTreeSet<String>, Result<()>) {
        let mut others = BTreeSet::new();
        for i in 1.. {
            let res = todo.iter().try_for_each(|n| self.build(n));
            let (mine, rest): (BTreeSet<_>, BTreeSet<_>) = services(roots, &watch.drain()).into_iter().partition(|n| set.contains(&n.as_str()));
            others.extend(rest);
            // The others in `set` see their changes when they restart.
            let mine: BTreeSet<_> = mine.into_iter().filter(|n| self.cfg.services[n].build.is_some()).collect();
            if mine.is_empty() || i == REBUILDS || STOP.load(Ordering::Relaxed) {
                if !mine.is_empty() {
                    eprintln!("forge dev: files of {} change during each build; save again if your last edit is missing", Vec::from_iter(mine).join(", "));
                }
                return (others, res);
            }
            if res.is_ok() {
                todo.clear();
            }
            todo.extend(mine);
        }
        unreachable!()
    }

    /// Incremental `forge build` of the service's dir; unchanged sources are cache hits.
    fn build(&mut self, name: &str) -> Result<()> {
        let Some(dir) = &self.cfg.services[name].build else { return Ok(()) };
        eprintln!("forge dev: building {name}");
        let (target, _) = crate::build::service(&self.base.join(dir)).with_context(|| format!("build {name}"))?;
        self.built.insert(name.into(), target);
        Ok(())
    }

    /// (service, absolute dir) for every `watch` path and `build` dir.
    fn watch_roots(&self) -> Result<Vec<(&'a str, PathBuf)>> {
        let mut roots = Vec::new();
        for (name, svc) in &self.cfg.services {
            for p in svc.watch.iter().chain(&svc.build) {
                let abs = std::fs::canonicalize(self.base.join(p)).with_context(|| format!("{name}: watch {p}"))?;
                roots.push((name.as_str(), abs));
            }
        }
        Ok(roots)
    }

    // shortcut: one container per service, `replicas` is ignored in dev; Phase 4 runs replicas.
    fn start(&mut self, name: &'a str) -> Result<()> {
        let svc = &self.cfg.services[name];
        let i = self.order.iter().position(|n| *n == name).unwrap_or(0);
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.current_dir(&self.base).args(["run", "--name", name]).args(self.net.args(self.addr(name)?));
        for p in &svc.ports {
            cmd.args(["-p", p]);
        }
        for v in &svc.volumes {
            cmd.arg("-v").arg(crate::orch::volume_arg(&self.project, v)?);
        }
        cmd.args(svc.cap_add.iter().map(|c| format!("--cap-add={c}")));
        crate::pass_env(&mut cmd, svc.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        cmd.arg(svc.image.as_ref().unwrap_or_else(|| &self.built[name])).arg("--").args(&svc.cmd);
        let attached = self.debug == Some(name);
        if !attached {
            // Own process group: Ctrl-C reaches only us, and we stop services in reverse order.
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        }
        // If we die without cleaning up, our services go too: nothing outlives `forge dev`.
        unsafe { cmd.pre_exec(|| (libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == 0).then_some(()).ok_or_else(std::io::Error::last_os_error)) };
        let mut child = cmd.spawn().with_context(|| format!("start {name}"))?;
        let prefix = logs::prefix(name, self.width, logs::color_for(i));
        let show = self.only.is_none_or(|o| o == name);
        if let Some(o) = child.stdout.take() {
            logs::pump(o, prefix.clone(), show);
        }
        if let Some(e) = child.stderr.take() {
            logs::pump(e, prefix, show);
        }
        let pidfile = exec::pidfile(name);
        std::fs::create_dir_all(pidfile.parent().unwrap())?;
        std::fs::write(&pidfile, child.id().to_string())?;
        eprintln!("forge dev: started {name} (pid {})", child.id());
        self.running.insert(name, child);
        self.sync_net();
        self.wait_healthy(name)
    }

    /// Healthy = `health.cmd` passes inside the container; without one, the container is up and its first
    /// published port answers.
    fn wait_healthy(&mut self, name: &str) -> Result<()> {
        let svc = &self.cfg.services[name];
        let run_pid = self.running[name].id();
        let deadline = Instant::now() + UP_TIMEOUT;
        while exec::init_pid(run_pid).is_none() {
            self.alive(name, deadline)?;
        }
        if let Some(h) = &svc.health {
            let exe = std::env::current_exe()?;
            for _ in 0..h.retries.max(1) {
                let ok = Command::new(&exe).args(["exec", name, "--"]).args(&h.cmd).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
                if ok.success() {
                    eprintln!("forge dev: {name} is healthy");
                    return Ok(());
                }
                let next = Instant::now() + Duration::from_secs(h.interval_secs);
                while Instant::now() < next {
                    self.alive(name, next + UP_TIMEOUT)?;
                }
            }
            bail!("{name}: health check {:?} failed {} times", h.cmd, h.retries);
        }
        if let Some(p) = svc.ports.first() {
            let (mut addr, _) = crate::parse_port(p)?;
            if addr.ip().is_unspecified() {
                addr.set_ip([127, 0, 0, 1].into());
            }
            while !answers(addr) {
                self.alive(name, deadline)?;
            }
        }
        eprintln!("forge dev: {name} is up");
        Ok(())
    }

    /// One wait step: fails if we're stopping, the service died, or the deadline passed.
    fn alive(&mut self, name: &str, deadline: Instant) -> Result<()> {
        if STOP.load(Ordering::Relaxed) {
            bail!("interrupted");
        }
        if let Some(st) = self.running.get_mut(name).context("not running")?.try_wait()? {
            bail!("{name} exited while starting ({st})");
        }
        if Instant::now() > deadline {
            bail!("{name}: not up after {}s", UP_TIMEOUT.as_secs());
        }
        sleep(TICK);
        Ok(())
    }

    fn stop(&mut self, name: &str) {
        let Some(mut child) = self.running.remove(name) else { return };
        let pid = child.id();
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let deadline = Instant::now() + STOP_TIMEOUT;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            sleep(TICK);
        }
        if matches!(child.try_wait(), Ok(None)) {
            eprintln!("forge dev: {name} ignored SIGTERM, killing it");
            let _ = child.kill();
            let _ = child.wait();
            // A SIGKILLed `forge run` can't remove its overlay; its files belong to subuids, hence `unshare`.
            let scratch = crate::image::data_dir().join("containers").join(format!("{name}-{pid}"));
            if scratch.exists() {
                let _ = Command::new(std::env::current_exe().unwrap_or_default()).arg("unshare").arg("--").arg("rm").arg("-rf").arg(&scratch).status();
            }
        }
        let _ = std::fs::remove_file(exec::pidfile(name));
        self.sync_net();
        eprintln!("forge dev: stopped {name}");
    }

    /// Service `order[i]` lives at host number i + 2 of the project network.
    fn addr(&self, name: &str) -> Result<std::net::Ipv4Addr> {
        crate::orch::net_addr(self.order.iter().position(|n| *n == name).context("unknown service")? as u32 + 2)
    }

    /// Hosts file and firewall for the containers running now.
    fn sync_net(&mut self) {
        let members: Vec<crate::orch::Member> = self
            .running
            .iter()
            .filter_map(|(n, c)| Some(crate::orch::Member { name: n.to_string(), service: n.to_string(), run_pid: c.id(), addr: self.addr(n).ok()?, serving: true }))
            .collect();
        if let Err(e) = self.net.update(&members, &self.policies) {
            eprintln!("forge dev: {e:#}");
        }
    }

    /// Report services that exited on their own. They stay down until a watched file changes.
    fn reap(&mut self) {
        let exited: Vec<_> = self.running.iter_mut().filter_map(|(n, c)| Some((*n, c.try_wait().ok()??))).collect();
        for (n, st) in exited {
            eprintln!("forge dev: {n} exited ({st})");
            self.running.remove(n);
            let _ = std::fs::remove_file(exec::pidfile(n));
            self.sync_net();
        }
    }

    /// Rebuild what changed, then restart it and its dependents. Failures are reported, not fatal: fix and save again.
    /// Returns the services that changed during the builds and weren't restarted.
    fn restart(&mut self, changed: &BTreeSet<String>, watch: &mut watch::Watch, roots: &[(&str, PathBuf)]) -> BTreeSet<String> {
        let set = restart_set(self.cfg, &self.order, changed);
        // Build before stopping anything, so a broken build leaves the old version running.
        let (others, built) = self.build_all(changed.clone(), &set, watch, roots);
        if let Err(e) = built {
            eprintln!("forge dev: {e:#}");
            return others;
        }
        eprintln!("forge dev: restarting {}", set.join(", "));
        for n in set.iter().rev() {
            self.stop(n);
        }
        for n in set {
            if let Err(e) = self.start(n) {
                eprintln!("forge dev: {e:#}");
                break;
            }
        }
        others
    }
}

/// `forge run` accepts on the host port before the app listens and hangs up if the app doesn't answer
/// inside, so "connected" isn't enough: the connection must stay open (or greet us).
fn answers(addr: SocketAddr) -> bool {
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
    match s.read(&mut [0u8; 1]) {
        Ok(n) => n > 0,
        Err(e) => matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_service_and_dependents() {
        let cfg = Config::parse(
            "[services.db]\nimage='x'\n[services.cache]\nimage='x'\ndepends_on=['db']\n\
             [services.web]\nimage='x'\ndepends_on=['cache']\n[services.docs]\nimage='x'",
        )
        .unwrap();
        let order = cfg.start_order().unwrap();
        let set = |c: &[&str]| restart_set(&cfg, &order, &c.iter().map(|s| s.to_string()).collect());
        assert_eq!(set(&["db"]), ["db", "cache", "web"]);
        assert_eq!(set(&["cache"]), ["cache", "web"]);
        assert_eq!(set(&["web"]), ["web"]);
        assert_eq!(set(&["docs", "web"]), ["docs", "web"]);
        assert!(set(&[]).is_empty());
    }
}
