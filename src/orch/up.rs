//! `forge up`: the foreground controller. Each pass compares the services file with the live
//! replicas (plan.rs) and applies the difference; replicas are `forge run` child processes.

use super::autoscale::{self, Scaler};
use super::health::{self, Probe};
use super::detach::{self, follow, replica_log, tail};
use super::manage::{apply_marker, applied_file, read_scale, restart_marker, scale_file, write_whole};
use super::plan::{self, Action, Health, Seen, Want};
use super::check::Runs;
use super::keep::Kept;
use super::{Aborted, CRASH_LOOP, Failing, Member, NET_ADDRS, Net, Own, Policy, ReplicaState, State, alive, lock, net_addr, own_project, read_state, state_dir, stop_left, volume_arg};
use crate::config::{Autoscale, Config, Service};
use anyhow::{Context, Result, bail};
use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

/// Removed from the load balancer this long before SIGTERM, so in-flight requests finish.
pub(super) const DRAIN: Duration = Duration::from_secs(1);
/// SIGKILL a replica that ignores SIGTERM this long.
pub(super) const GRACE: Duration = Duration::from_secs(10);

/// A starting replica is probed this soon, then at twice its age, up to every second.
const FIRST_PROBE: Duration = Duration::from_millis(100);

pub(super) static STOP: AtomicBool = AtomicBool::new(false);
/// Write end of a self-pipe: the signal handler wakes the controller loop through it (unset: it doesn't).
static WAKE: AtomicI32 = AtomicI32::new(-1);

pub(super) extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
    let fd = WAKE.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

/// Everything that makes a replica: when it changes, replicas are replaced.
#[derive(Debug, Clone, Hash, Serialize, Deserialize)]
pub(super) struct Spec {
    pub(super) target: String,
    /// Build digest for `build` services: a new build changes the spec, which rolls it out.
    pub(super) build: Option<String>,
    /// Digest of an image's config, which lists its layers: what a tag names may change, as with `forge pull`.
    #[serde(default)]
    pub(super) image: Option<String>,
    pub(super) cmd: Vec<String>,
    pub(super) env: Vec<String>,
    /// `-v` arguments, named volumes already resolved to their host directory.
    pub(super) volumes: Vec<String>,
    /// Published ports: the host address the controller listens on, and the container port.
    pub(super) ports: Vec<(SocketAddr, u16)>,
    /// CPU quota in µs per 100ms period.
    pub(super) cpu_quota: Option<u64>,
    pub(super) memory_mb: Option<u64>,
    #[serde(default)]
    pub(super) more: More,
}

/// Keys that came later. Without them a service keeps the hash it had, so that a new forge doesn't replace its replicas.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct More {
    pub(super) cap_add: Vec<String>,
    pub(super) pids: Option<u64>,
    /// Published UDP ports, as `Spec::ports` has the TCP ones.
    #[serde(default)]
    pub(super) udp: Vec<(SocketAddr, u16)>,
}

impl Hash for More {
    fn hash<H: Hasher>(&self, h: &mut H) {
        if *self != More::default() {
            (&self.cap_add, self.pids).hash(h);
            if !self.udp.is_empty() {
                self.udp.hash(h);
            }
        }
    }
}

impl Spec {
    /// Every published port: host address, container port, UDP. A replica's internal ports are in this order.
    pub(super) fn published(&self) -> impl Iterator<Item = (SocketAddr, u16, bool)> + '_ {
        self.ports.iter().map(|(a, c)| (*a, *c, false)).chain(self.more.udp.iter().map(|(a, c)| (*a, *c, true)))
    }
}

struct Svc {
    spec: Rc<Spec>,
    hash: u64,
    replicas: u32,
    autoscale: Option<Autoscale>,
    depends_on: Vec<String>,
    /// (probe, interval, retries)
    health: (Option<Vec<String>>, Duration, u32),
    fails: u32,
    next_start: Instant,
    /// How the last failed replica ended, and the last line it printed.
    last: (String, String),
    aborted: Option<Aborted>,
    /// A replica of this spec ended by itself since the last pass.
    crashed: bool,
}

impl Svc {
    /// Hash of the spec that should run: the file's, unless its rollout was aborted.
    fn running(&self) -> u64 {
        self.aborted.as_ref().map_or(self.hash, |a| a.good.0)
    }

    fn failed(&mut self, reason: String, output: String) {
        self.fails += 1;
        self.next_start = Instant::now() + plan::backoff(self.fails);
        self.last = (reason, output);
    }

    fn failing(&self) -> Option<Failing> {
        let wait = self.next_start.saturating_duration_since(Instant::now()).as_secs_f64().ceil() as u64;
        (self.fails > 0).then(|| Failing { count: self.fails, reason: self.last.0.clone(), output: self.last.1.clone(), retry_at: super::unix_now() + wait })
    }
}

struct Replica {
    id: u64,
    service: String,
    name: String,
    spec: Rc<Spec>,
    hash: u64,
    pid: u32,
    /// Internal loopback port per published port.
    ports: Vec<u16>,
    /// Address on the project network.
    addr: std::net::Ipv4Addr,
    health: Health,
    /// When it became healthy.
    healthy_at: Option<Instant>,
    fails: u32,
    started: Instant,
    next_probe: Instant,
    probing: bool,
    stopping: Option<Instant>,
    termed: bool,
    cgroup: Option<PathBuf>,
    /// Its log file, and where its own output starts there.
    log: Option<(PathBuf, u64)>,
}

enum Event {
    Exited(u64, io::Result<ExitStatus>),
    Probe(u64, bool),
    /// A stop signal arrived; `STOP` says so, this only wakes the loop.
    Stop,
    /// The file that `load` read, and what each service runs, built or pulled.
    Loaded(Result<(Config, Built)>),
}

/// By service: what `forge run` takes, the build's digest and the image's.
type Built = BTreeMap<String, (String, Option<String>, Option<String>)>;

/// How to wait for a replica: those of an earlier controller aren't our children.
enum Proc {
    Child(Child),
    Adopted(u32),
}

pub(super) type Backends = Arc<Mutex<Vec<SocketAddr>>>;

struct Ctl {
    file: PathBuf,
    dir: PathBuf,
    project: String,
    order: Vec<String>,
    svcs: BTreeMap<String, Svc>,
    replicas: Vec<Replica>,
    next_id: u64,
    /// Where to look for the next replica's address: not at the one just freed, which clients may remember.
    next_addr: u32,
    /// Replica counts from `forge scale`, over the file's.
    scale: BTreeMap<String, (u32, u64)>,
    /// One per service with `autoscale`.
    scalers: BTreeMap<String, Scaler>,
    /// When the autoscaled replicas were last looked at, and the CPU time (µs) that each had used, by id.
    cpu: (Instant, HashMap<u64, u64>),
    /// By published address and whether it is UDP.
    proxies: HashMap<(SocketAddr, bool), Backends>,
    /// cgroup v2 directory replica groups are created in, and the controllers it delegates.
    cgroup: Option<(PathBuf, String)>,
    cg_warned: HashSet<&'static str>,
    dead_cgroups: Vec<PathBuf>,
    net: Net,
    kept: Kept,
    /// Network rules per service; applied live, so changing them doesn't restart replicas.
    policies: BTreeMap<String, Policy>,
    tx: Sender<Event>,
    /// The text a `load` under way read, saved as the applied file once loaded.
    loading: Option<String>,
}

pub fn up(file: &Path) -> Result<()> {
    let (dir, project) = own_project(file)?;
    let mut kept = Kept::take();
    for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        unsafe { signal(sig, SigHandler::Handler(on_stop)) }?; // first, so that a stop during the start leaves no network behind
    }
    let _lock = match kept.get("lock") {
        Some(l) => l.into(),
        None => lock(&dir, &project)?,
    };
    let mut old = read_state(&project);
    if let Some(st) = old.as_ref().filter(|st| alive(st.controller, "up")) {
        bail!("project {project} is already up (controller pid {})", st.controller);
    }
    let net = old.as_ref().and_then(|st| Net::adopt(&project, "up", st.net?, st.vips.clone(), &mut kept));
    if net.is_none() && let Some(st) = old.take() {
        if st.replicas.iter().any(|r| alive(r.pid, &r.name)) {
            println!("forge: stopping what an earlier controller of project {project} left");
        }
        stop_left(&st);
    }
    crate::fwd::raise_nofile();
    let log = detach::log_path(file)?;
    fs::create_dir_all(state_dir(&project))?;
    if old.is_none() {
        let _ = fs::remove_file(scale_file(&project));
    }
    let (tx, rx) = channel();
    let (mut wake_r, wake_w) = io::pipe()?;
    WAKE.store(wake_w.into_raw_fd(), Ordering::Relaxed);
    let wake_tx = tx.clone();
    thread::spawn(move || {
        let mut b = [0u8; 16];
        while wake_r.read(&mut b).is_ok_and(|n| n > 0) && wake_tx.send(Event::Stop).is_ok() {}
    });
    let mut c = Ctl {
        file: std::path::absolute(file)?,
        dir,
        project: project.clone(),
        order: vec![],
        svcs: BTreeMap::new(),
        replicas: vec![],
        next_id: 1,
        next_addr: old.as_ref().map_or(0, |st| st.next_addr),
        scale: BTreeMap::new(),
        scalers: BTreeMap::new(),
        cpu: (Instant::now(), HashMap::new()),
        proxies: HashMap::new(),
        cgroup: cgroup_parent(),
        cg_warned: HashSet::new(),
        dead_cgroups: vec![],
        net: match net {
            Some(n) => n,
            None => Net::open(&project, "up", &kept)?,
        },
        kept,
        policies: BTreeMap::new(),
        tx,
        loading: None,
    };
    // The healthy replicas of a controller that died take connections while the services load, which may build.
    for r in old.iter().flat_map(|st| &st.replicas).filter(|r| r.health == "healthy" && alive(r.pid, &r.name)) {
        let Some(own) = &r.own else { continue };
        for ((addr, _, udp), port) in own.spec.published().zip(&own.ports) {
            c.publish(addr, udp).with_context(|| format!("publish {addr}"))?.lock().unwrap().push(SocketAddr::from(([127, 0, 0, 1], *port)));
        }
    }
    // One that takes over running replicas goes on with what was applied, unless `forge apply` asked for the file.
    let asked = fs::remove_file(apply_marker(&project)).is_ok();
    let applied = applied_file(&project);
    let from = if old.is_some() && !asked && applied.exists() { applied } else { c.file.clone() };
    c.load(&from)?;
    let (cfg, built) = loop {
        if let Ok(Event::Loaded(r)) = rx.recv() {
            break r?;
        }
    };
    c.loaded(cfg, built)?;
    match old {
        Some(st) => c.adopt(st),
        None => println!("forge: project {} up; Ctrl-C (or `forge down`) stops it", c.project),
    }
    c.net.stays = c.kept.on();
    c.kept.send("up", None);
    while !STOP.load(Ordering::Relaxed) && alive(c.net.holder(), "net") {
        if c.kept.on() {
            let _ = detach::rotate(&log);
        }
        c.reload_if_asked();
        c.autoscale();
        c.reconcile();
        c.probe();
        c.write_state();
        // Wake when the next probe is due (at most a second from now), or as soon as a replica exits,
        // a probe answers or a stop signal arrives.
        let now = Instant::now();
        let due = c
            .replicas
            .iter()
            .filter(|r| !r.probing && r.stopping.is_none() && r.health != Health::Unhealthy) // the ones probe() would probe
            .map(|r| r.next_probe.saturating_duration_since(now))
            .min();
        if let Ok(ev) = rx.recv_timeout(due.unwrap_or(Duration::MAX).min(Duration::from_secs(1))) {
            c.handle(ev);
        }
        while let Ok(ev) = rx.try_recv() {
            c.handle(ev);
        }
    }
    c.net.stays = false;
    c.shutdown(&rx);
    let _ = fs::remove_file(state_dir(&c.project).join("state.json"));
    if !STOP.load(Ordering::Relaxed) {
        bail!("the network of project {} ended", c.project);
    }
    Ok(())
}

impl Ctl {
    /// Take over the replicas of a controller that died. Which of them still run shows at once: their exits are events.
    fn adopt(&mut self, st: State) {
        println!("forge: a new controller for project {}", self.project);
        for (name, scaler) in &mut self.scalers {
            let (s, count) = (&self.svcs[name], st.desired.get(name).map_or(0, |d| d.0));
            if let Some(a) = s.autoscale.as_ref().filter(|_| count > 0) {
                *scaler = Scaler::new(count.clamp(s.replicas, a.max), Instant::now());
            }
        }
        self.scale = read_scale(&self.project);
        for (name, a) in st.aborted {
            if let Some(s) = self.svcs.get_mut(&name).filter(|s| s.hash == a.hash) {
                s.aborted = Some(a);
            }
        }
        for r in st.replicas {
            let (Some(own), Ok(hash)) = (r.own, u64::from_str_radix(&r.spec, 16)) else { continue };
            // Started by a version that recorded no image digest, it runs the file's spec if nothing else differs.
            let hash = self.svcs.get(&r.service).filter(|s| own.spec.image.is_none() && same_but_image(&s.spec, &own.spec)).map_or(hash, |s| s.hash);
            self.net.restore(own.addr, r.pid, own.resolved);
            let now = Instant::now();
            let log = replica_log(&self.project, &r.name);
            let follower = fs::File::open(&log).ok().and_then(|mut f| Some((f.seek(SeekFrom::End(0)).ok()?, f)));
            let replica = Replica {
                id: 0,
                spec: self.svcs.get(&r.service).filter(|s| s.hash == hash).map_or_else(|| Rc::new(own.spec), |s| s.spec.clone()),
                service: r.service,
                name: r.name,
                hash,
                pid: r.pid,
                ports: own.ports,
                addr: own.addr,
                health: match r.health.as_str() {
                    "healthy" => Health::Healthy,
                    "unhealthy" => Health::Unhealthy,
                    _ => Health::Starting,
                },
                healthy_at: (r.health == "healthy").then_some(now),
                fails: 0,
                started: now,
                next_probe: now,
                probing: false,
                stopping: (r.health == "stopping").then_some(now),
                termed: false,
                cgroup: r.cgroup,
                log: follower.as_ref().map(|(end, _)| (log.clone(), *end)),
            };
            self.watch(replica, Proc::Adopted(r.pid), follower.map(|(_, f)| (f, log)));
        }
    }

    /// Add a replica, report its exit, and copy its log to ours.
    fn watch(&mut self, mut r: Replica, mut proc: Proc, follower: Option<(fs::File, PathBuf)>) {
        let (id, name, tx) = (self.next_id, r.name.clone(), self.tx.clone());
        self.next_id += 1;
        r.id = id;
        self.replicas.push(r);
        thread::spawn(move || {
            let follower = follower.map(|(log, path)| {
                let (done, rx) = channel();
                (done, thread::spawn(move || follow(log, &path, rx)))
            });
            let status = match &mut proc {
                Proc::Child(c) => c.wait(),
                Proc::Adopted(pid) => wait_gone(*pid, &name).and_then(|()| Err(io::Error::other("exit status unknown, another controller started it"))),
            };
            if let Some((done, t)) = follower {
                drop(done);
                let _ = t.join(); // its last words come before our "crashed", "finished" or "stopped" line
            }
            let _ = tx.send(Event::Exited(id, status));
        });
    }

    fn wanted(&self, service: &str) -> u32 {
        match (self.scale.get(service), self.scalers.get(service)) {
            (Some((0, _)), _) => 0,
            (_, Some(s)) => s.count,
            (Some((n, _)), None) => *n,
            (None, None) => self.svcs[service].replicas,
        }
    }

    /// Set the count of services with `autoscale` from the CPU their replicas used since the last look, the memory
    /// they use and the pressure they are under.
    fn autoscale(&mut self) {
        let now = Instant::now();
        let took = now - self.cpu.0;
        if self.scalers.is_empty() || took < autoscale::EVERY {
            return;
        }
        let stats = super::inspect::stats();
        let mine = stats.as_array().into_iter().flatten().filter(|r| r["project"] == self.project.as_str());
        let used: HashMap<&str, (u64, u64)> = mine.filter_map(|r| Some((r["name"].as_str()?, (r["cpu_usec"].as_u64()?, r["memory"].as_u64()?)))).collect();
        // Only healthy ones: what a replica uses to start says nothing about the load.
        let healthy = self.replicas.iter().filter(|r| r.health == Health::Healthy && r.stopping.is_none());
        let healthy: Vec<&Replica> = healthy.collect();
        let usec: HashMap<u64, u64> = healthy.iter().filter_map(|r| Some((r.id, used.get(r.name.as_str())?.0))).collect();
        for (name, scaler) in &mut self.scalers {
            let svc = &self.svcs[name];
            let Some(a) = svc.autoscale.as_ref().filter(|_| self.scale.get(name).is_none_or(|s| s.0 > 0)) else { continue };
            let cpus = svc.spec.cpu_quota.map_or(1.0, |q| q as f64 / 100_000.0);
            let mine = self.replicas.iter().filter(|r| r.service == *name);
            let each: Vec<f64> = mine
                .filter_map(|r| Some(usec.get(&r.id)?.saturating_sub(*self.cpu.1.get(&r.id)?)))
                .map(|u| u as f64 / took.as_micros() as f64 / cpus * 100.0)
                .collect();
            let theirs = || healthy.iter().filter(|r| r.service == *name);
            let mb = svc.spec.memory_mb.unwrap_or(0).max(1) as f64;
            let memory: f64 = theirs().filter_map(|r| used.get(r.name.as_str())).map(|u| u.1 as f64 / (mb * 1048576.0) * 100.0).sum();
            let pressure: f64 = theirs().filter_map(|r| autoscale::pressure(r.cgroup.as_ref()?)).sum();
            let before = scaler.count;
            let (need, all, unit) = autoscale::need(a, each.iter().sum(), memory, pressure);
            scaler.look(need, each.len() < before as usize, svc.replicas, a, now);
            if scaler.count != before {
                println!("forge: {name} uses {:.0}{unit} on average; scaling {before} to {}", all / f64::from(before), scaler.count);
            }
        }
        self.cpu = (now, usec);
    }

    /// Read the file and build or pull its services, which may take long, beside the loop: `Event::Loaded` brings the result.
    fn load(&mut self, from: &Path) -> Result<()> {
        let text = fs::read_to_string(from).with_context(|| format!("read {}", from.display()))?;
        let cfg = Config::parse(&text).with_context(|| format!("in {}", from.display()))?;
        let (dir, tx) = (self.dir.clone(), self.tx.clone());
        self.loading = Some(text);
        thread::spawn(move || drop(tx.send(Event::Loaded(prepare(&dir, &cfg).map(|built| (cfg, built))))));
        Ok(())
    }

    fn loaded(&mut self, cfg: Config, mut built: Built) -> Result<()> {
        let text = self.loading.take();
        let order: Vec<String> = cfg.start_order()?.into_iter().map(String::from).collect();
        let ns = cfg.namespace.clone().unwrap_or_else(|| self.project.clone());
        let names: Vec<String> = cfg.services.keys().cloned().collect();
        self.net.can_join(&ns, &names)?; // before anything changes, so that a refused `apply` leaves things as they were
        let now = Instant::now();
        let mut svcs = BTreeMap::new();
        for (name, s) in &cfg.services {
            if STOP.load(Ordering::Relaxed) {
                bail!("stopped");
            }
            let spec = self.spec(name, s, built.remove(name).context("not loaded")?)?;
            for (addr, _, udp) in spec.published() {
                self.publish(addr, udp).with_context(|| format!("service {name}: publish {addr}"))?;
            }
            let runs = Runs::new(&self.dir, &spec.target, &spec.cmd, spec.env.clone()).with_context(|| format!("service {name}"))?;
            runs.check(&self.dir, &s.volumes).with_context(|| format!("service {name}"))?;
            let mut h = DefaultHasher::new();
            spec.hash(&mut h);
            // A changed service starts afresh: the edit may be the fix.
            let old = self.svcs.get(name);
            let same = old.filter(|o| o.hash == h.finish());
            let hc = s.health.as_ref();
            svcs.insert(
                name.clone(),
                Svc {
                    spec: Rc::new(spec),
                    hash: h.finish(),
                    replicas: s.replicas,
                    autoscale: s.autoscale.clone(),
                    depends_on: s.depends_on.clone(),
                    health: (
                        hc.map(|h| h.cmd.clone()),
                        Duration::from_secs(hc.map_or(5, |h| h.interval_secs).max(1)),
                        hc.map_or(3, |h| h.retries).max(1),
                    ),
                    fails: same.map_or(0, |o| o.fails),
                    next_start: same.map_or(now, |o| o.next_start),
                    last: same.map(|o| o.last.clone()).unwrap_or_default(),
                    aborted: same.and_then(|o| o.aborted.clone()),
                    crashed: same.is_some_and(|o| o.crashed),
                },
            );
        }
        self.policies = cfg.services.iter().map(|(n, s)| Ok((n.clone(), Policy::of(s)?))).collect::<Result<_>>()?;
        self.net.add_vips(svcs.keys())?;
        self.net.link(&cfg.links, &ns, &names)?;
        self.scalers = svcs
            .iter()
            .filter_map(|(n, s)| {
                let a = s.autoscale.as_ref()?;
                let count = self.scalers.get(n).map_or(s.replicas, |old| old.count.clamp(s.replicas, a.max));
                Some((n.clone(), Scaler::new(count, now)))
            })
            .collect();
        self.svcs = svcs;
        self.order = order;
        if let Some(t) = text
            && let Err(e) = write_whole(&applied_file(&self.project), t.as_bytes())
        {
            eprintln!("forge: {e:#}; a new controller would start from the config applied before");
        }
        Ok(())
    }

    /// The load balancer's list for a published address, which it listens on from now on.
    fn publish(&mut self, addr: SocketAddr, udp: bool) -> Result<Backends> {
        if let Some(b) = self.proxies.get(&(addr, udp)) {
            return Ok(b.clone());
        }
        // shortcut: a listener stays bound until `up` exits even if its port leaves the file; rebind on reload if that matters.
        let key = if udp { format!("{addr}/udp") } else { addr.to_string() };
        let b = Backends::default();
        let to = b.clone();
        if udp {
            let s = match self.kept.get(&key) {
                Some(s) => s.into(),
                None => std::net::UdpSocket::bind(addr)?,
            };
            self.kept.send(&key, Some(&s));
            thread::spawn(move || crate::fwd::forward_udp(vec![(s, round_robin(to))]).inspect_err(|e| eprintln!("forge: load balancer {e}")));
        } else {
            let l = match self.kept.get(&key) {
                Some(l) => l.into(),
                None => TcpListener::bind(addr)?,
            };
            self.kept.send(&key, Some(&l));
            thread::spawn(move || proxy(l, to, crate::fwd::balance));
        }
        self.proxies.insert((addr, udp), b.clone());
        Ok(b)
    }

    fn spec(&self, name: &str, s: &Service, (target, build, image): (String, Option<String>, Option<String>)) -> Result<Spec> {
        let volumes = s.volumes.iter().map(|v| volume_arg(&self.project, v)).collect::<Result<Vec<_>>>()?;
        let ports = s.ports.iter().map(|p| crate::parse_port(p)).collect::<Result<Vec<_>>>().with_context(|| format!("service {name}"))?;
        Ok(Spec {
            target,
            build,
            image,
            cmd: s.cmd.clone(),
            env: s.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
            volumes,
            ports: ports.iter().filter(|p| !p.2).map(|(a, c, _)| (*a, *c)).collect(),
            cpu_quota: s.cpus.map(|c| (c * 100_000.0) as u64),
            memory_mb: s.memory_mb,
            more: More { cap_add: s.cap_add.clone(), pids: s.pids, udp: ports.iter().filter(|p| p.2).map(|(a, c, _)| (*a, *c)).collect() },
        })
    }

    fn reload_if_asked(&mut self) {
        // One asked for during a load is done after it.
        if self.loading.is_some() || fs::remove_file(apply_marker(&self.project)).is_err() {
            return;
        }
        if let Err(e) = self.load(&self.file.clone()) {
            eprintln!("forge: {e:#}; keeping the previous config");
        }
    }

    fn handle(&mut self, ev: Event) {
        match ev {
            Event::Exited(id, status) => {
                let Some(i) = self.replicas.iter().position(|r| r.id == id) else { return };
                let r = self.replicas.remove(i);
                self.dead_cgroups.extend(r.cgroup);
                let finished = status.as_ref().is_ok_and(|s| s.success());
                let status = status.map_or_else(|e| e.to_string(), |s| s.to_string());
                if r.stopping.is_some() {
                    println!("forge: {} stopped", r.name);
                } else if fs::remove_file(restart_marker(&self.project, &r.name)).is_ok() {
                    println!("forge: {} restarting", r.name);
                } else if let Some(s) = self.svcs.get_mut(&r.service) {
                    s.crashed |= r.hash == s.hash;
                    let what = if finished { "finished" } else { "crashed" };
                    let hint = if finished { " (its command ended normally, but a service needs one that keeps running)" } else { "" };
                    s.failed(format!("{what}, {status}{hint}"), r.log.map(|(p, from)| last_line(&p, from)).unwrap_or_default());
                    let looping = if s.fails == CRASH_LOOP { format!("; crash loop: failed {}x in a row", s.fails) } else { String::new() };
                    println!("forge: {} {what} ({status}){looping}; restarting in {:?}", r.name, plan::backoff(s.fails));
                }
            }
            Event::Stop => {}
            Event::Loaded(_) if STOP.load(Ordering::Relaxed) => {}
            Event::Loaded(r) => match r.and_then(|(cfg, built)| self.loaded(cfg, built)) {
                Ok(()) => println!("forge: reloaded {}", self.file.display()),
                Err(e) => {
                    self.loading = None;
                    eprintln!("forge: {e:#}; keeping the previous config");
                }
            },
            Event::Probe(id, ok) => {
                let Some(r) = self.replicas.iter_mut().find(|r| r.id == id) else { return };
                r.probing = false;
                if ok {
                    r.fails = 0;
                    if r.health == Health::Starting {
                        r.health = Health::Healthy;
                        r.healthy_at = Some(Instant::now());
                        println!("forge: {} healthy", r.name);
                    }
                } else if r.health == Health::Healthy {
                    r.fails += 1;
                    let retries = self.svcs.get(&r.service).map_or(3, |s| s.health.2);
                    if r.fails >= retries {
                        r.health = Health::Unhealthy;
                        println!("forge: {} unhealthy after {} failed checks; replacing it", r.name, r.fails);
                    }
                }
            }
        }
    }

    fn reconcile(&mut self) {
        let now = Instant::now();
        for r in self.replicas.iter_mut().filter(|r| r.health == Health::Starting && r.stopping.is_none()) {
            let (_, interval, retries) = self.svcs.get(&r.service).map_or((None, Duration::ZERO, 0), |s| s.health.clone());
            // Generous: the first start of an image also sets up its overlay.
            if now - r.started > Duration::from_secs(30) + interval * retries {
                r.health = Health::Unhealthy;
                println!("forge: {} never became healthy", r.name);
            }
        }
        let scale = read_scale(&self.project);
        for (name, scaler) in &mut self.scalers {
            let s = &self.svcs[name];
            if let (Some(to), Some(a)) = (scale.get(name).filter(|to| to.0 > 0 && self.scale.get(name) != Some(to)), &s.autoscale) {
                *scaler = Scaler::new(to.0.clamp(s.replicas, a.max), now);
            }
        }
        self.scale = scale;
        for n in &self.order {
            let wanted = self.wanted(n);
            let hash = self.svcs[n].running();
            let well = self.replicas.iter().filter(|r| r.service == *n && r.hash == hash && r.stopping.is_none() && r.health == Health::Healthy && now - r.started >= plan::STABLE).count();
            // One healthy check isn't a recovery: it may crash a second later, again and again. Stopping a service clears it too.
            if well >= wanted as usize {
                let s = self.svcs.get_mut(n).unwrap();
                (s.fails, s.next_start) = (0, s.next_start.min(now));
            }
        }
        let desired: Vec<(String, Want)> = self
            .order
            .iter()
            .map(|n| {
                let s = &self.svcs[n];
                let (aborted, good) = s.aborted.as_ref().map(|a| (a.hash, a.good.0)).unzip();
                let w = Want { replicas: self.wanted(n), hash: s.hash, depends_on: s.depends_on.clone(), can_start: now >= s.next_start, aborted, good, crashed: s.crashed };
                (n.clone(), w)
            })
            .collect();
        let seen: Vec<Seen> = self
            .replicas
            .iter()
            .filter(|r| r.stopping.is_none())
            .map(|r| {
                let window = self.svcs.get(&r.service).map_or(plan::SETTLE, |s| plan::settle(s.health.1, s.health.2));
                // A failed check since it turned healthy may be the first of those that make it unhealthy.
                let settled = r.fails == 0 && r.healthy_at.is_some_and(|t| now - t >= window);
                Seen { id: r.id, service: r.service.clone(), hash: r.hash, health: r.health, settled }
            })
            .collect();
        self.svcs.values_mut().for_each(|s| s.crashed = false);
        for a in plan::plan(&desired, &seen) {
            match a {
                Action::Start { service, hash } => {
                    if let Err(e) = self.start(&service, hash) {
                        eprintln!("forge: start {service}: {e:#}");
                        self.svcs.get_mut(&service).unwrap().failed(format!("start: {e:#}"), String::new());
                    }
                }
                Action::Stop(id) => {
                    let r = self.replicas.iter_mut().find(|r| r.id == id).unwrap();
                    r.stopping = Some(now);
                    if let (Health::Unhealthy, Some(s)) = (r.health, self.svcs.get_mut(&r.service)) {
                        s.failed("failed its health check".into(), r.log.as_ref().map(|(p, from)| last_line(p, *from)).unwrap_or_default());
                    }
                }
                Action::Abort { service, hash } => {
                    println!("forge: rollout of {service} aborted: the new spec crashed or never became healthy; keeping the old one until the file changes");
                    // The replica whose spec the planner goes on with.
                    let old = self.replicas.iter().find(|r| r.service == service && r.hash != hash && r.stopping.is_none() && r.health != Health::Unhealthy).unwrap();
                    self.svcs.get_mut(&service).unwrap().aborted = Some(Aborted { hash, good: (old.hash, (*old.spec).clone()) });
                }
            }
        }
        for r in &mut self.replicas {
            let Some(since) = r.stopping else { continue };
            if now - since >= DRAIN + GRACE {
                let _ = kill(Pid::from_raw(r.pid as i32), Signal::SIGKILL);
            } else if now - since >= DRAIN && !r.termed {
                let _ = kill(Pid::from_raw(r.pid as i32), Signal::SIGTERM);
                r.termed = true;
            }
        }
        self.dead_cgroups.retain(|p| fs::remove_dir(p).is_err());
        // Only healthy replicas that aren't stopping take connections.
        for (&(addr, udp), b) in &self.proxies {
            let live = self.replicas.iter().filter(|r| r.health == Health::Healthy && r.stopping.is_none());
            let ports = live.flat_map(|r| r.spec.published().zip(&r.ports).filter(|((h, _, u), _)| (*h, *u) == (addr, udp)).map(|(_, p)| SocketAddr::from(([127, 0, 0, 1], *p))));
            *b.lock().unwrap() = ports.collect();
        }
        // A service's name on the network points only at replicas taking traffic.
        let members: Vec<Member> = self
            .replicas
            .iter()
            .map(|r| Member { name: r.name.clone(), service: r.service.clone(), run_pid: r.pid, addr: r.addr, serving: r.health == Health::Healthy && r.stopping.is_none() })
            .collect();
        if let Err(e) = self.net.update(&members, &self.policies) {
            eprintln!("forge: {e:#}");
        }
    }

    fn start(&mut self, service: &str, hash: u64) -> Result<()> {
        let svc = &self.svcs[service];
        // A start with an old hash keeps an aborted rollout's old spec running.
        let spec = if hash == svc.hash { svc.spec.clone() } else { Rc::new(svc.aborted.as_ref().context("old spec gone")?.good.1.clone()) };
        let name = (1..).map(|i| format!("{service}-{i}")).find(|n| !self.replicas.iter().any(|r| r.name == *n)).unwrap();
        // shortcut: the port is free when we look but another process could take it before the replica binds; a failed bind just crashes and retries.
        let free = |udp: bool| Ok(if udp { std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()? } else { TcpListener::bind("127.0.0.1:0")?.local_addr()? }.port());
        let ports = spec.published().map(|(_, _, udp)| free(udp)).collect::<Result<Vec<u16>>>()?;

        // Replicas keep their address until they exit, so one that none of them has never collides.
        let free = |n: &u32| !self.replicas.iter().any(|r| u32::from(r.addr) & 0xffff == n + 2);
        let n = (0..NET_ADDRS).map(|i| (self.next_addr + i) % NET_ADDRS).find(free).context("the project network is full")?;
        self.next_addr = n + 1;
        let addr = net_addr(n + 2)?;
        let cgroup = cgroup(self.cgroup.as_ref(), &mut self.cg_warned, format!("forge-{}-{name}", self.project), &spec);
        let mut cmd = run_command(&crate::exe(), &spec, &name, self.net.args(addr), ([127, 0, 0, 1].into(), &ports), cgroup.as_deref())?;
        cmd.current_dir(&self.dir);
        // Off a terminal each replica logs to its own file, which we copy to our output. The file, unlike a
        // pipe, keeps the replica running if we die.
        // shortcut: logs are never rotated and are kept twice (here and in up.log); cap them when they fill a disk.
        let mut log_from = None;
        let follower = if io::stdout().is_terminal() {
            None
        } else {
            let path = replica_log(&self.project, &name);
            fs::create_dir_all(path.parent().unwrap())?;
            let out = fs::OpenOptions::new().create(true).append(true).open(&path)?;
            // The image's user, whoever that is, may open it again as /dev/stdout; the closed directory keeps others out.
            fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
            out.set_permissions(fs::Permissions::from_mode(0o622))?;
            let mut log = fs::File::open(&path)?;
            let end = log.seek(SeekFrom::End(0))?; // a predecessor's output was copied already
            log_from = Some((path.clone(), end));
            cmd.stdout(out.try_clone()?).stderr(out);
            Some((log, path))
        };
        let child = cmd.spawn().context("spawn forge run")?;
        let pid = child.id();
        println!("forge: {name} starting (pid {pid})");
        let now = Instant::now();
        let replica = Replica {
            id: 0, // `watch` gives it one
            service: service.into(),
            name,
            spec,
            hash,
            pid,
            ports,
            addr,
            health: Health::Starting,
            healthy_at: None,
            fails: 0,
            started: now,
            next_probe: now + FIRST_PROBE,
            probing: false,
            stopping: None,
            termed: false,
            cgroup,
            log: log_from,
        };
        self.watch(replica, Proc::Child(child), follower);
        self.write_state(); // a controller that takes over must know it
        Ok(())
    }

    fn probe(&mut self) {
        let now = Instant::now();
        for r in &mut self.replicas {
            if r.probing || r.stopping.is_some() || r.health == Health::Unhealthy || now < r.next_probe {
                continue;
            }
            let (cmd, interval, _) = &self.svcs.get(&r.service).map_or((None, Duration::from_secs(5), 3), |s| s.health.clone());
            let p = probe_for(cmd.as_ref(), r.spec.ports.first().map(|p| p.1));
            // Poll starting replicas fast at first, backing off to every second, so they join the load
            // balancer (and unblock their dependents) soon after they are ready.
            r.next_probe = now + if r.health == Health::Starting { (now - r.started).clamp(FIRST_PROBE, Duration::from_secs(1)) } else { *interval };
            r.probing = true;
            let (id, pid, tx, timeout) = (r.id, r.pid, self.tx.clone(), *interval);
            thread::spawn(move || drop(tx.send(Event::Probe(id, health::probe(pid, &p, timeout)))));
        }
    }

    fn write_state(&self) {
        let st = State {
            controller: std::process::id(),
            keeper: self.kept.on().then(std::os::unix::process::parent_id),
            net: Some((self.net.holder(), self.net.pasta())),
            vips: self.net.vips().clone(),
            next_addr: self.next_addr,
            file: self.file.clone(),
            desired: self.svcs.iter().map(|(n, s)| (n.clone(), (self.wanted(n), format!("{:016x}", s.hash)))).collect(),
            replicas: self
                .replicas
                .iter()
                .map(|r| ReplicaState {
                    name: r.name.clone(),
                    service: r.service.clone(),
                    pid: r.pid,
                    spec: format!("{:016x}", r.hash),
                    health: if r.stopping.is_some() { "stopping".into() } else { format!("{:?}", r.health).to_lowercase() },
                    ports: r.spec.published().zip(&r.ports).map(|((h, c, udp), p)| format!("{h}->127.0.0.1:{p}->{c}{}", if udp { "/udp" } else { "" })).collect(),
                    cgroup: r.cgroup.clone(),
                    own: Some(Own { spec: (*r.spec).clone(), ports: r.ports.clone(), addr: r.addr, resolved: self.net.resolved(r.addr) }),
                })
                .collect(),
            aborted: self.svcs.iter().filter_map(|(n, s)| Some((n.clone(), s.aborted.clone()?))).collect(),
            failing: self.svcs.iter().filter_map(|(n, s)| Some((n.clone(), s.failing()?))).collect(),
        };
        let dir = state_dir(&self.project);
        let tmp = dir.join("state.json.tmp");
        // Write then rename, so `ps` and `down` never read half a file.
        let res = serde_json::to_vec_pretty(&st).map_err(io::Error::other).and_then(|b| write_private(&tmp, &b)).and_then(|_| fs::rename(&tmp, dir.join("state.json")));
        if let Err(e) = res {
            eprintln!("forge: write state: {e}");
        }
    }

    /// Stop dependents before their dependencies: services in reverse start order, each fully before the next.
    fn shutdown(&mut self, rx: &Receiver<Event>) {
        println!("forge: stopping project {}", self.project);
        let mut order: Vec<String> = self.order.iter().rev().cloned().collect();
        order.extend(self.replicas.iter().map(|r| r.service.clone()).filter(|s| !self.order.contains(s)));
        for svc in order {
            let now = Instant::now();
            for r in self.replicas.iter_mut().filter(|r| r.service == svc) {
                let _ = kill(Pid::from_raw(r.pid as i32), Signal::SIGTERM);
                r.stopping.get_or_insert(now);
            }
            let mut killed = false;
            while self.replicas.iter().any(|r| r.service == svc) {
                match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(ev) => self.handle(ev),
                    Err(_) if !killed && now.elapsed() > GRACE => {
                        for r in self.replicas.iter().filter(|r| r.service == svc) {
                            let _ = kill(Pid::from_raw(r.pid as i32), Signal::SIGKILL);
                        }
                        killed = true;
                    }
                    Err(_) => {}
                }
            }
        }
        if !self.dead_cgroups.is_empty() {
            thread::sleep(Duration::from_millis(200)); // let the last containers' processes leave their cgroups
        }
        for cg in self.dead_cgroups.drain(..) {
            let _ = fs::remove_dir(cg);
        }
    }
}

/// Does `old` differ from `new` in nothing but the image digest?
fn same_but_image(new: &Spec, old: &Spec) -> bool {
    serde_json::to_value(Spec { image: old.image.clone(), ..new.clone() }).ok() == serde_json::to_value(old).ok()
}

/// Build or pull what each service runs, each in a process of its own: they fork, which a process with threads may
/// do only to exec, and a stop signal can end them.
fn prepare(dir: &Path, cfg: &Config) -> Result<Built> {
    let mut built = Built::new();
    for (name, s) in &cfg.services {
        // shortcut: `build` services are rebuilt only at start and when forge.toml changes, not on source edits; that's `forge dev`'s job.
        let (target, build) = match (&s.image, &s.build) {
            (Some(img), _) => (img.clone(), None),
            (None, Some(d)) => {
                let out = forge(Command::new(crate::exe()).arg("build-service").arg(dir.join(d))).with_context(|| format!("build {name}"))?;
                let (target, digest) = out.trim_end().split_once('\n').with_context(|| format!("build {name}: no image"))?;
                (target.to_string(), Some(digest.to_string()))
            }
            (None, None) => unreachable!("Config::parse requires image or build"),
        };
        let config = crate::image::dir(&target).join("config.json");
        if !dir.join(&target).is_dir() && !config.exists() {
            forge(Command::new(crate::exe()).args(["pull", &target])).with_context(|| format!("service {name}"))?;
        }
        let image = if s.image.is_some() && !dir.join(&target).is_dir() {
            let c = fs::read(&config).with_context(|| format!("service {name}: read {}", config.display()))?;
            Some(Sha256::digest(c).iter().map(|b| format!("{b:02x}")).collect())
        } else {
            None
        };
        built.insert(name.clone(), (target, build, image));
    }
    Ok(built)
}

/// Run a forge command until it ends or a stop signal arrives; what it printed to stdout.
fn forge(cmd: &mut Command) -> Result<String> {
    // Its own group, so that a stop ends its children too.
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).process_group(0);
    // shortcut: a SIGKILLed controller leaves it running only if it dies between our fork and this; it then ends by itself.
    unsafe { cmd.pre_exec(|| nix::sys::prctl::set_pdeathsig(Signal::SIGKILL).map_err(io::Error::from)) };
    let mut child = cmd.spawn()?;
    let mut out = child.stdout.take().context("no stdout")?;
    let read = thread::spawn(move || {
        let mut s = String::new();
        out.read_to_string(&mut s).map(|_| s)
    });
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if STOP.load(Ordering::Relaxed) {
            let _ = kill(Pid::from_raw(-(child.id() as i32)), Signal::SIGKILL); // not yet waited for, so still its group
        }
        thread::sleep(Duration::from_millis(50));
    };
    if STOP.load(Ordering::Relaxed) {
        bail!("stopped");
    }
    if !status.success() {
        bail!("forge {} failed ({status})", cmd.get_args().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" "));
    }
    Ok(read.join().map_err(|_| anyhow::anyhow!("read panicked"))??)
}

/// The state holds the services' environment, which may have passwords.
pub(super) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)
}

/// Block until a process that isn't our child ends.
fn wait_gone(pid: u32, name: &str) -> io::Result<()> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Ok(()); // it has ended
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // Looked at after the open, its name shows that the pid hasn't gone to another process.
    while alive(pid, name) && unsafe { libc::poll(&mut p, 1, -1) } < 0 {}
    Ok(())
}

/// The last line with text that a replica printed to its log, from byte `from` on, without control characters.
fn last_line(log: &Path, from: u64) -> String {
    let len = fs::metadata(log).map_or(0, |m| m.len());
    if len == from || len == 0 {
        return String::new();
    }
    let text = tail(log, 5).unwrap_or_default();
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    line.chars().filter(|c| !c.is_control()).take(300).collect()
}

/// `forge run` for one replica: `net` args, ports published on `publish`, in its own process group
/// (Ctrl-C reaches only its controller, which stops replicas in order) and, if given, its cgroup.
pub(super) fn run_command(exe: &Path, spec: &Spec, name: &str, net: Vec<String>, publish: (IpAddr, &[u16]), cgroup: Option<&Path>) -> Result<Command> {
    let mut cmd = Command::new(exe);
    cmd.args(["run", "--name", name]).args(net);
    for v in &spec.volumes {
        cmd.args(["-v", v]);
    }
    cmd.args(spec.more.cap_add.iter().map(|c| format!("--cap-add={c}")));
    crate::pass_env(&mut cmd, spec.env.iter().filter_map(|e| e.split_once('=')));
    for ((_, ctr, udp), p) in spec.published().zip(publish.1) {
        cmd.args(["-p", &format!("{}:{p}:{ctr}{}", publish.0, if udp { "/udp" } else { "" })]);
    }
    cmd.arg(&spec.target).arg("--").args(&spec.cmd);
    cmd.stdin(Stdio::null()).process_group(0);
    unsafe { cmd.pre_exec(|| Ok(crate::fwd::restore_nofile())) };
    if let Some(cg) = cgroup {
        let procs = CString::new(cg.join("cgroup.procs").into_os_string().into_encoded_bytes())?;
        // Join the cgroup before exec, so the whole container starts inside it. Syscalls only: we just forked.
        unsafe {
            cmd.pre_exec(move || {
                let fd = libc::open(procs.as_ptr(), libc::O_WRONLY);
                if fd < 0 || libc::write(fd, b"0".as_ptr().cast(), 1) != 1 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(fd);
                Ok(())
            })
        };
    }
    Ok(cmd)
}

/// The health cmd if there is one, else a TCP connect to the first published container port, else "running".
pub(super) fn probe_for(cmd: Option<&Vec<String>>, port: Option<u16>) -> Probe {
    match (cmd, port) {
        (Some(c), _) => Probe::Cmd(c.clone()),
        (None, Some(port)) => Probe::Tcp(port),
        (None, None) => Probe::Running,
    }
}

/// A cgroup with the spec's CPU, memory and process limits, if the user's systemd slice delegates those controllers.
// shortcut: creates the group directly under our parent slice instead of asking systemd for a scope over D-Bus; do that if systemd starts reaping them.
pub(super) fn cgroup(parent: Option<&(PathBuf, String)>, warned: &mut HashSet<&'static str>, dir_name: String, spec: &Spec) -> Option<PathBuf> {
    let limits = [
        ("cpu", "cpu.max", spec.cpu_quota.map(|q| format!("{q} 100000")), true),
        ("memory", "memory.max", spec.memory_mb.map(|m| (m << 20).to_string()), true),
        // Only a limit that the user asked for is worth a warning.
        ("pids", "pids.max", Some(spec.more.pids.unwrap_or(crate::PIDS).to_string()), spec.more.pids.is_some()),
    ];
    let mut set = vec![];
    for (ctl, file, value, warn) in limits {
        let Some(value) = value else { continue };
        match parent {
            Some((_, have)) if have.split_whitespace().any(|c| c == ctl) => set.push((file, value)),
            _ if warn && warned.insert(ctl) => {
                eprintln!(
                    "forge: warning: {ctl} limits need cgroup v2 delegation of `{ctl}`; skipping them. \
                     Start forge under a delegated scope to get it: systemd-run --user --scope -p Delegate=yes forge up"
                )
            }
            _ => {}
        }
    }
    let (parent, _) = parent.filter(|_| !set.is_empty())?;
    let dir = parent.join(&dir_name);
    let made = fs::create_dir(&dir).or_else(|e| if e.kind() == io::ErrorKind::AlreadyExists { Ok(()) } else { Err(e) });
    match made.and_then(|_| set.iter().try_for_each(|(f, v)| fs::write(dir.join(f), v))) {
        Ok(()) => Some(dir),
        Err(e) => {
            eprintln!("forge: warning: cgroup {}: {e}; running {dir_name} without limits", dir.display());
            let _ = fs::remove_dir(&dir);
            None
        }
    }
}

/// cgroup v2: the parent of our own cgroup, if we may create groups in it, and its delegated controllers.
pub(super) fn cgroup_parent() -> Option<(PathBuf, String)> {
    let own = fs::read_to_string("/proc/self/cgroup").ok()?.lines().find_map(|l| l.strip_prefix("0::").map(String::from))?;
    let parent = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/')).parent()?.to_path_buf();
    let ctl = fs::read_to_string(parent.join("cgroup.subtree_control")).ok()?;
    nix::unistd::access(&parent, nix::unistd::AccessFlags::W_OK).ok()?;
    Some((parent, ctl))
}

/// Round-robin each connection to a healthy replica, skipping any that refuse (one that just died).
/// `run` is `fwd::forward`, or `balance` for replicas on this machine.
pub(super) fn proxy(listener: TcpListener, backends: Backends, run: fn(Vec<(TcpListener, crate::fwd::Dial)>) -> io::Result<()>) {
    if let Err(e) = run(vec![(listener, round_robin(backends))]) {
        eprintln!("forge: load balancer {e}");
    }
}

/// Every backend, starting from the next one each time.
fn round_robin(backends: Backends) -> crate::fwd::Dial {
    let next = std::sync::atomic::AtomicUsize::new(0);
    Arc::new(move || {
        let list = backends.lock().unwrap();
        let n = next.fetch_add(1, Ordering::Relaxed);
        (0..list.len()).map(|i| list[(n + i) % list.len()]).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new forge must not replace the replicas of a service that didn't change. (`image` does change it; `adopt` handles that.)
    #[test]
    fn new_keys_change_no_hash() {
        let spec = Spec { target: "x".into(), build: None, image: None, cmd: vec![], env: vec![], volumes: vec![], ports: vec![], cpu_quota: None, memory_mb: Some(1), more: More::default() };
        let hash = |v: &dyn Fn(&mut DefaultHasher)| {
            let mut h = DefaultHasher::new();
            v(&mut h);
            h.finish()
        };
        let old = hash(&|h| (&spec.target, &spec.build, &spec.image, &spec.cmd, &spec.env, &spec.volumes, &spec.ports, &spec.cpu_quota, &spec.memory_mb).hash(h));
        assert_eq!(hash(&|h| spec.hash(h)), old);
        let more = Spec { more: More { cap_add: vec!["NET_ADMIN".into()], ..More::default() }, ..spec.clone() };
        assert_ne!(hash(&|h| more.hash(h)), old);
        let more = Spec { more: More { pids: Some(10), ..More::default() }, ..spec.clone() };
        assert_ne!(hash(&|h| more.hash(h)), old);
        let more = Spec { more: More { udp: vec![(([0, 0, 0, 0], 53).into(), 53)], ..More::default() }, ..spec.clone() };
        assert_ne!(hash(&|h| more.hash(h)), old);
        // A service with `cap_add` keeps the hash it had before `udp` came.
        let cap = More { cap_add: vec!["NET_ADMIN".into()], ..More::default() };
        assert_eq!(hash(&|h| cap.hash(h)), hash(&|h| (&cap.cap_add, cap.pids).hash(h)));
    }

    #[test]
    fn replicas_get_a_process_limit() {
        let dir = std::env::temp_dir().join(format!("forge-cg-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut spec = Spec { target: "x".into(), build: None, image: None, cmd: vec![], env: vec![], volumes: vec![], ports: vec![], cpu_quota: None, memory_mb: None, more: More::default() };
        let parent = Some((dir.clone(), "cpu memory pids".into()));
        let max = |spec: &Spec, name: &str| fs::read_to_string(cgroup(parent.as_ref(), &mut HashSet::new(), name.into(), spec).unwrap().join("pids.max")).unwrap();
        let default = max(&spec, "a");
        spec.more.pids = Some(10);
        let set = max(&spec, "b");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!((default.as_str(), set.as_str()), ("4096", "10"));
    }

    #[test]
    fn adopts_replicas_from_before_image_digests() {
        let old: Spec = serde_json::from_str(r#"{"target":"alpine","build":null,"cmd":["sleep"],"env":[],"volumes":[],"ports":[],"cpu_quota":null,"memory_mb":null}"#).unwrap();
        let new = Spec { image: Some("ab".into()), ..old.clone() };
        assert!(same_but_image(&new, &old));
        assert!(!same_but_image(&Spec { cmd: vec![], ..new }, &old));
    }
}
