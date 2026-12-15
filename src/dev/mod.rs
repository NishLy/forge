//! `fastcon dev`: run fastcon.toml's services in the foreground with hot reload and merged logs.
//! Each service is a child `fastcon run`, so the runtime is reused unchanged and nothing outlives us.

mod exec;
mod logs;
mod watch;

pub use exec::exec;

use crate::config::{Config, Service};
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

struct Dev<'a> {
    cfg: &'a Config,
    /// fastcon.toml's directory: relative volumes, build and watch paths resolve against it.
    base: PathBuf,
    /// Project name, as `fastcon up` derives it: named volumes are shared with `up`.
    project: String,
    /// Shared network: service `order[i]` is at host number i + 2, under its own name.
    net: crate::orch::Net,
    policies: BTreeMap<String, crate::orch::Policy>,
    order: Vec<&'a str>,
    running: BTreeMap<&'a str, Child>,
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
    let base = std::fs::canonicalize(file)?.parent().context("fastcon.toml has no parent dir")?.to_path_buf();
    let order = cfg.start_order()?;
    let project = crate::orch::project(file)?.1;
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
        width: cfg.services.keys().map(|k| k.len()).max().unwrap_or(0),
        only,
        debug,
    };
    dev.prepare()?;
    let roots = dev.watch_roots()?;
    let (_watcher, events) = watch::watcher(&roots.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>())?;

    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_stop as *const () as libc::sighandler_t) };
    }
    let res = dev.order.clone().into_iter().try_for_each(|n| dev.start(n));
    if res.is_ok() {
        // No drain here: builds ran before the watcher existed and containers only write under the
        // ignored `rootfs`, so anything seen now is a real edit (e.g. one saved while services started).
        let mut pending = watch::Debounce::default();
        while !STOP.load(Ordering::Relaxed) {
            if let Ok(p) = events.recv_timeout(TICK) {
                let hit = roots.iter().filter(|(_, r)| watch::matches(r, &p)).map(|(s, _)| s.to_string());
                pending.add(hit, Instant::now());
            }
            if let Some(changed) = pending.take(Instant::now()) {
                dev.restart(&changed);
                // Builds and restarts write into watched dirs; those writes are not edits.
                drain(&events);
            }
            dev.reap();
        }
    }
    eprintln!("fastcon dev: stopping");
    for n in dev.order.clone().into_iter().rev() {
        dev.stop(n);
    }
    // Ctrl-C during start-up is a normal way out, not an error.
    res.or_else(|e| if STOP.load(Ordering::Relaxed) { Ok(()) } else { Err(e) })
}

fn drain<T>(rx: &std::sync::mpsc::Receiver<T>) {
    while rx.try_recv().is_ok() {}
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
    fn prepare(&mut self) -> Result<()> {
        for &n in &self.order {
            let svc = &self.cfg.services[n];
            match &svc.image {
                Some(img) if !self.base.join(img).is_dir() => drop(crate::image::get(img, false)?),
                _ => self.build(n)?,
            }
        }
        Ok(())
    }

    /// Incremental `fastcon build` of the service's dir; unchanged sources are cache hits.
    fn build(&self, name: &str) -> Result<()> {
        let Some(dir) = &self.cfg.services[name].build else { return Ok(()) };
        eprintln!("fastcon dev: building {name}");
        crate::build::service(&self.base.join(dir)).with_context(|| format!("build {name}"))?;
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

    fn target(&self, svc: &Service) -> String {
        match (&svc.image, &svc.build) {
            (Some(img), _) => img.clone(),
            (None, Some(b)) => Path::new(b).join("rootfs").display().to_string(),
            (None, None) => unreachable!("Config::parse requires image or build"),
        }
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
        for (k, v) in &svc.env {
            cmd.arg("-e").arg(format!("{k}={v}"));
        }
        cmd.arg(self.target(svc)).arg("--").args(&svc.cmd);
        let attached = self.debug == Some(name);
        if !attached {
            // Own process group: Ctrl-C reaches only us, and we stop services in reverse order.
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        }
        // If we die without cleaning up, our services go too: nothing outlives `fastcon dev`.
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
        eprintln!("fastcon dev: started {name} (pid {})", child.id());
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
                    eprintln!("fastcon dev: {name} is healthy");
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
        eprintln!("fastcon dev: {name} is up");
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
            eprintln!("fastcon dev: {name} ignored SIGTERM, killing it");
            let _ = child.kill();
            let _ = child.wait();
            // A SIGKILLed `fastcon run` can't remove its overlay; its files belong to subuids, hence `unshare`.
            let scratch = crate::image::data_dir().join("containers").join(format!("{name}-{pid}"));
            if scratch.exists() {
                let _ = Command::new(std::env::current_exe().unwrap_or_default()).arg("unshare").arg("--").arg("rm").arg("-rf").arg(&scratch).status();
            }
        }
        let _ = std::fs::remove_file(exec::pidfile(name));
        self.sync_net();
        eprintln!("fastcon dev: stopped {name}");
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
            eprintln!("fastcon dev: {e:#}");
        }
    }

    /// Report services that exited on their own. They stay down until a watched file changes.
    fn reap(&mut self) {
        let exited: Vec<_> = self.running.iter_mut().filter_map(|(n, c)| Some((*n, c.try_wait().ok()??))).collect();
        for (n, st) in exited {
            eprintln!("fastcon dev: {n} exited ({st})");
            self.running.remove(n);
            let _ = std::fs::remove_file(exec::pidfile(n));
            self.sync_net();
        }
    }

    /// Rebuild what changed, then restart it and its dependents. Failures are reported, not fatal: fix and save again.
    fn restart(&mut self, changed: &BTreeSet<String>) {
        // Build before stopping anything, so a broken build leaves the old version running.
        if let Err(e) = changed.iter().try_for_each(|n| self.build(n)) {
            eprintln!("fastcon dev: {e:#}");
            return;
        }
        let set = restart_set(self.cfg, &self.order, changed);
        eprintln!("fastcon dev: restarting {}", set.join(", "));
        for n in set.iter().rev() {
            self.stop(n);
        }
        for n in set {
            if let Err(e) = self.start(n) {
                eprintln!("fastcon dev: {e:#}");
                return;
            }
        }
    }
}

/// `fastcon run` accepts on the host port before the app listens and hangs up if the app doesn't answer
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
