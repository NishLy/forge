//! `forge cluster up|ps|down`: `forge up` across node agents (agent.rs). The same reconcile
//! loop and planner (plan.rs); replicas are placed by [`schedule`] and started over HTTP, and
//! published ports are load-balanced by this controller to each replica's `agent-host:port`.
//!
//! Recovery:
//! - Each pass polls every agent's `/node` and `/replicas`: that is the heartbeat. A node that
//!   doesn't answer for [`LOST_AFTER`] is marked lost and its replicas are dropped from the observed
//!   state, so the planner starts them again on the remaining nodes.
//! - When a lost node answers again, the replicas of this project it still runs are strays of the
//!   old placement: they are stopped. It takes new replicas like any other node; nothing is moved back.
//! - A (re)started controller adopts every replica of the project a node reports on first contact
//!   (each is labeled with project, service and spec hash). A matching hash is kept as is, so a
//!   restarted controller neither duplicates nor restarts replicas; another hash is an old spec and
//!   is replaced by a rolling update.
//!
//! Out of scope:
//! - Container-to-container networking across nodes: replicas get no project network (and so no
//!   internet); they are reached only through published ports. `internet`/`egress`/`ingress`/`autoscale` are ignored.
//! - `build =` services: cluster mode needs `image`, pushed to a registry every node can pull from.
//! - Volume data migration: a named volume lives on each node separately; a rescheduled replica
//!   gets that node's (maybe empty) copy.

use super::agent::{HealthReq, NodeInfo, Rep as AgentRep, StartReq};
use super::plan::{self, Action, Health, Seen, Want};
use super::up::{Backends, DRAIN, GRACE, STOP, on_stop, proxy};
use super::{State, alive, named_volume, project, wait_gone};
use crate::config::{Config, Service};
use crate::image::data_dir;
use anyhow::{Context, Result, bail};
use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::unistd::Pid;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, thread};

/// A node that hasn't answered for this long is lost.
const LOST_AFTER: Duration = Duration::from_secs(5);

/// `nodes.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodesFile {
    /// Relative to nodes.toml; the same token for every agent.
    token_file: PathBuf,
    /// Agent addresses, `ip:port`.
    // shortcut: IPs only, no DNS names; resolve once at load if nodes get names.
    nodes: Vec<SocketAddr>,
}

/// A node's room for one more replica, as the scheduler sees it.
#[derive(Clone, Copy, Debug)]
pub struct Load {
    pub free_cpus: f64,
    pub free_memory_mb: u64,
    /// Replicas of the service being placed already on this node.
    pub same_service: usize,
    pub replicas: usize,
}

/// The node for a replica requesting `cpus` and `memory_mb`; None = node down. Only nodes with
/// room; then fewest replicas of the same service (spread), fewest replicas overall, first listed.
pub fn schedule(nodes: &[Option<Load>], cpus: f64, memory_mb: u64) -> Option<usize> {
    let fits = |l: &Load| l.free_cpus + 1e-9 >= cpus && l.free_memory_mb >= memory_mb;
    (0..nodes.len()).filter_map(|i| Some((i, nodes[i]?))).filter(|(_, l)| fits(l)).min_by_key(|(i, l)| (l.same_service, l.replicas, *i)).map(|(i, _)| i)
}

/// HTTP+JSON client for the agents.
struct Client {
    token: String,
    fast: ureq::Agent,
    /// Starts can pull an image first.
    slow: ureq::Agent,
}

impl Client {
    fn new(nodes_file: &Path) -> Result<(Client, Vec<SocketAddr>)> {
        let text = fs::read_to_string(nodes_file).with_context(|| format!("read {}", nodes_file.display()))?;
        let nf: NodesFile = toml::from_str(&text).with_context(|| format!("in {}", nodes_file.display()))?;
        let tf = std::path::absolute(nodes_file)?.parent().unwrap().join(&nf.token_file);
        let token = fs::read_to_string(&tf).with_context(|| format!("token file {}", tf.display()))?.trim().to_string();
        let agent = |secs| ureq::Agent::config_builder().proxy(None).http_status_as_error(false).timeout_global(Some(Duration::from_secs(secs))).build().into();
        Ok((Client { token, fast: agent(2), slow: agent(600) }, nf.nodes))
    }

    fn call<T: DeserializeOwned>(&self, method: &str, node: SocketAddr, path: &str, body: Option<&StartReq>) -> Result<T> {
        let url = format!("http://{node}{path}");
        let auth = format!("Bearer {}", self.token);
        let mut resp = match (method, body) {
            ("GET", _) => self.fast.get(&url).header("Authorization", &auth).call(),
            ("DELETE", _) => self.fast.delete(&url).header("Authorization", &auth).call(),
            (_, b) => self.slow.post(&url).header("Authorization", &auth).header("Content-Type", "application/json").send(serde_json::to_vec(&b)?),
        }
        .with_context(|| format!("{method} {url}"))?;
        let text = resp.body_mut().read_to_string()?;
        if !resp.status().is_success() {
            bail!("{method} {url}: HTTP {}: {text}", resp.status().as_u16());
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// This project's replicas on a node.
    fn list(&self, node: SocketAddr, project: &str) -> Result<Vec<AgentRep>> {
        Ok(self.call::<Vec<AgentRep>>("GET", node, "/replicas", None)?.into_iter().filter(|r| r.req.project == project).collect())
    }

    fn stop(&self, node: SocketAddr, project: &str, name: &str) -> Result<()> {
        self.call::<serde_json::Value>("DELETE", node, &format!("/replicas/{project}/{name}"), None).map(drop)
    }
}

#[derive(PartialEq)]
enum NodeState {
    /// Not reached yet: its replicas are adopted on first contact.
    New,
    Up,
    /// Missed its heartbeats: its replicas were rescheduled, and any it still runs are strays.
    Lost,
}

struct Node {
    addr: SocketAddr,
    state: NodeState,
    last_ok: Instant,
    info: Option<NodeInfo>,
    /// This project's replica names on the agent at the last poll, strays included.
    names: Vec<String>,
}

struct Svc {
    hash: u64,
    replicas: u32,
    depends_on: Vec<String>,
    /// (controller address, container port) per published port.
    publish: Vec<(SocketAddr, u16)>,
    fails: u32,
    next_start: Instant,
    aborted: Option<u64>,
}

struct Replica {
    id: u64,
    node: usize,
    name: String,
    service: String,
    hash: u64,
    health: Health,
    /// (container port, host port on the node).
    published: Vec<(u16, u16)>,
    stopping: Option<Instant>,
    /// DELETE sent.
    deleted: bool,
}

struct Ctl {
    file: PathBuf,
    project: String,
    client: Client,
    nodes: Vec<Node>,
    mtime: Option<SystemTime>,
    order: Vec<String>,
    svcs: BTreeMap<String, Svc>,
    /// Start request (`name` empty) of every spec loaded; an aborted rollout starts the old one again.
    specs: HashMap<u64, StartReq>,
    replicas: Vec<Replica>,
    next_id: u64,
    proxies: HashMap<SocketAddr, Backends>,
}

/// What a service asks to keep closed, or to reach, that a cluster doesn't give it.
fn exposed(name: &str, s: &Service, publish: &[(SocketAddr, u16)]) -> Vec<String> {
    let mut out = vec![];
    for (addr, ctr) in publish.iter().filter(|(a, _)| a.ip().is_loopback()) {
        out.push(format!("warning: service {name}: {addr} is only where this machine listens; port {ctr} of each replica is also open, without a password, to whoever reaches its node's address"));
    }
    if !s.ingress.is_empty() {
        out.push(format!("warning: service {name}: `ingress` does nothing in a cluster; whoever reaches a node's address can connect"));
    }
    if !s.egress.is_empty() {
        out.push(format!("warning: service {name}: `egress` is ignored: replicas in a cluster reach no outside address at all"));
    } else if s.internet {
        out.push(format!("service {name}: replicas in a cluster have no internet access"));
    }
    out
}

fn state_dir(project: &str) -> PathBuf {
    data_dir().join("cluster").join(project)
}

fn read_state(project: &str) -> Option<State> {
    serde_json::from_slice(&fs::read(state_dir(project).join("state.json")).ok()?).ok()
}

pub fn up(file: &Path, nodes_file: &Path) -> Result<()> {
    let (_, project) = project(file)?;
    if let Some(st) = read_state(&project)
        && alive(st.controller, "cluster")
    {
        bail!("project {project} is already up (controller pid {})", st.controller);
    }
    let (client, addrs) = Client::new(nodes_file)?;
    crate::fwd::raise_nofile();
    fs::create_dir_all(state_dir(&project))?;
    for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        unsafe { signal(sig, SigHandler::Handler(on_stop)) }?;
    }
    let now = Instant::now();
    let mut c = Ctl {
        file: std::path::absolute(file)?,
        project,
        client,
        nodes: addrs.into_iter().map(|addr| Node { addr, state: NodeState::New, last_ok: now, info: None, names: vec![] }).collect(),
        mtime: None,
        order: vec![],
        svcs: BTreeMap::new(),
        specs: HashMap::new(),
        replicas: vec![],
        next_id: 1,
        proxies: HashMap::new(),
    };
    c.mtime = fs::metadata(&c.file).and_then(|m| m.modified()).ok();
    c.load()?;
    println!("forge: project {} up on {} nodes; Ctrl-C (or `forge cluster down`) stops it", c.project, c.nodes.len());
    while !STOP.load(Ordering::Relaxed) {
        c.poll();
        c.reload_if_changed();
        c.reconcile();
        c.write_state();
        thread::sleep(Duration::from_secs(1));
    }
    c.shutdown();
    let _ = fs::remove_file(state_dir(&c.project).join("state.json"));
    Ok(())
}

impl Ctl {
    fn load(&mut self) -> Result<()> {
        let cfg = Config::load(&self.file)?;
        let order: Vec<String> = cfg.start_order()?.into_iter().map(String::from).collect();
        let now = Instant::now();
        let mut svcs = BTreeMap::new();
        for (name, s) in &cfg.services {
            if s.autoscale.is_some() {
                eprintln!("forge: service {name}: autoscale works in `forge up` only; running {} here", s.replicas);
            }
            let Some(image) = &s.image else { bail!("service {name}: cluster mode needs `image` (`build` is not supported: push the image to a registry the nodes can pull from)") };
            for v in &s.volumes {
                if !matches!(named_volume(v), Ok(Some(_))) {
                    bail!("service {name}: volume {v:?}: cluster mode supports named volumes only (kept per node)");
                }
            }
            let publish: Vec<(SocketAddr, u16)> = s.ports.iter().map(|p| crate::parse_port(p)).collect::<Result<_>>().with_context(|| format!("service {name}"))?;
            for w in exposed(name, s, &publish) {
                eprintln!("forge: {w}");
            }
            let hc = s.health.as_ref();
            let mut req = StartReq {
                project: self.project.clone(),
                service: name.clone(),
                name: String::new(),
                spec: String::new(),
                image: image.clone(),
                cmd: s.cmd.clone(),
                env: s.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
                volumes: s.volumes.clone(),
                ports: publish.iter().map(|p| p.1).collect(),
                cpus: s.cpus.unwrap_or(0.0),
                memory_mb: s.memory_mb.unwrap_or(0),
                check: HealthReq { cmd: hc.map(|h| h.cmd.clone()), interval_secs: hc.map_or(5, |h| h.interval_secs).max(1), retries: hc.map_or(3, |h| h.retries).max(1) },
            };
            // Stable across builds, unlike DefaultHasher: agents keep the label across controller upgrades.
            let hash = u64::from_be_bytes(Sha256::digest(serde_json::to_vec(&req)?)[..8].try_into()?);
            req.spec = format!("{hash:016x}");
            for (addr, _) in &publish {
                if !self.proxies.contains_key(addr) {
                    // shortcut: a listener stays bound until the controller exits even if its port leaves the file, as in `up`.
                    let l = TcpListener::bind(addr).with_context(|| format!("service {name}: publish {addr}"))?;
                    let b = Backends::default();
                    self.proxies.insert(*addr, b.clone());
                    thread::spawn(move || proxy(l, b));
                }
            }
            let old = self.svcs.get(name);
            self.specs.insert(hash, req);
            let svc = Svc {
                hash,
                replicas: s.replicas,
                depends_on: s.depends_on.clone(),
                publish,
                fails: old.map_or(0, |o| o.fails),
                next_start: old.map_or(now, |o| o.next_start),
                aborted: old.and_then(|o| o.aborted),
            };
            svcs.insert(name.clone(), svc);
        }
        self.svcs = svcs;
        self.order = order;
        Ok(())
    }

    fn reload_if_changed(&mut self) {
        let m = fs::metadata(&self.file).and_then(|m| m.modified()).ok();
        if m == self.mtime {
            return;
        }
        self.mtime = m;
        match self.load() {
            Ok(()) => println!("forge: reloaded {}", self.file.display()),
            Err(e) => eprintln!("forge: {e:#}; keeping the previous config"),
        }
    }

    /// Heartbeat every node and fold its replica list into the observed state.
    fn poll(&mut self) {
        let now = Instant::now();
        for i in 0..self.nodes.len() {
            let addr = self.nodes[i].addr;
            let got = self.client.call::<NodeInfo>("GET", addr, "/node", None).and_then(|info| Ok((info, self.client.list(addr, &self.project)?)));
            let (info, list) = match got {
                Ok(v) => v,
                Err(e) => {
                    let n = &mut self.nodes[i];
                    if n.state == NodeState::Up && now - n.last_ok > LOST_AFTER {
                        n.state = NodeState::Lost;
                        let gone = self.replicas.iter().filter(|r| r.node == i).count();
                        println!("forge: node {addr} lost ({e:#}); rescheduling its {gone} replicas");
                        self.replicas.retain(|r| r.node != i);
                    }
                    continue;
                }
            };
            let n = &mut self.nodes[i];
            let returning = n.state == NodeState::Lost;
            if n.state != NodeState::Up {
                println!("forge: node {} ({addr}) {}", info.name, if returning { "is back" } else { "up" });
            }
            (n.state, n.last_ok, n.info, n.names) = (NodeState::Up, now, Some(info), list.iter().map(|r| r.req.name.clone()).collect());

            // Ours that the agent no longer lists have exited.
            let svcs = &mut self.svcs;
            self.replicas.retain(|r| {
                if r.node != i || list.iter().any(|a| a.req.name == r.name) {
                    return true;
                }
                match (r.stopping, svcs.get_mut(&r.service)) {
                    (Some(_), _) => println!("forge: {} stopped", r.name),
                    (None, Some(s)) => {
                        s.fails += 1;
                        s.next_start = now + plan::backoff(s.fails);
                        println!("forge: {} on {addr} exited; restarting in {:?}", r.name, plan::backoff(s.fails));
                    }
                    (None, None) => {}
                }
                false
            });
            for a in list {
                let health = match a.health.as_str() {
                    "healthy" => Health::Healthy,
                    "unhealthy" => Health::Unhealthy,
                    _ => Health::Starting,
                };
                if let Some(r) = self.replicas.iter_mut().find(|r| r.node == i && r.name == a.req.name) {
                    if r.stopping.is_none() && r.health != health {
                        println!("forge: {} {}", r.name, a.health);
                        r.health = health;
                    }
                    r.published = a.published;
                } else if returning {
                    println!("forge: stopping stray {} on returning node {addr}", a.req.name);
                    let _ = self.client.stop(addr, &self.project, &a.req.name);
                } else if let Ok(hash) = u64::from_str_radix(&a.req.spec, 16) {
                    let stopping = (a.health == "stopping").then_some(now);
                    let old = if self.svcs.get(&a.req.service).is_some_and(|s| s.hash == hash) { "" } else { " (old spec)" };
                    println!("forge: adopted {} on {addr} (pid {}){old}", a.req.name, a.pid);
                    self.replicas.push(Replica { id: self.next_id, node: i, name: a.req.name, service: a.req.service, hash, health, published: a.published, stopping, deleted: stopping.is_some() });
                    self.next_id += 1;
                }
            }
        }
    }

    fn reconcile(&mut self) {
        let now = Instant::now();
        let desired: Vec<(String, Want)> = self
            .order
            .iter()
            .map(|n| {
                let s = &self.svcs[n];
                (n.clone(), Want { replicas: s.replicas, hash: s.hash, depends_on: s.depends_on.clone(), can_start: now >= s.next_start, aborted: s.aborted })
            })
            .collect();
        let seen: Vec<Seen> =
            self.replicas.iter().filter(|r| r.stopping.is_none()).map(|r| Seen { id: r.id, service: r.service.clone(), hash: r.hash, health: r.health }).collect();
        for a in plan::plan(&desired, &seen) {
            match a {
                Action::Start { service, hash } => {
                    if let Err(e) = self.start(&service, hash) {
                        eprintln!("forge: start {service}: {e:#}");
                        let s = self.svcs.get_mut(&service).unwrap();
                        s.fails += 1;
                        s.next_start = now + plan::backoff(s.fails);
                    }
                }
                Action::Stop(id) => {
                    let r = self.replicas.iter_mut().find(|r| r.id == id).unwrap();
                    r.stopping = Some(now);
                    if let (Health::Unhealthy, Some(s)) = (r.health, self.svcs.get_mut(&r.service)) {
                        s.fails += 1;
                        s.next_start = now + plan::backoff(s.fails);
                    }
                }
                Action::Abort { service, hash } => {
                    println!("forge: rollout of {service} aborted: the new spec never became healthy; keeping the old replicas");
                    self.svcs.get_mut(&service).unwrap().aborted = Some(hash);
                }
            }
        }
        // Out of the load balancer first; the agent gets the stop once in-flight requests are done.
        for r in self.replicas.iter_mut().filter(|r| !r.deleted && r.stopping.is_some_and(|s| now - s >= DRAIN)) {
            match self.client.stop(self.nodes[r.node].addr, &self.project, &r.name) {
                Ok(()) => r.deleted = true,
                Err(e) => eprintln!("forge: stop {}: {e:#}", r.name),
            }
        }
        for (addr, b) in &self.proxies {
            let mut list = vec![];
            for r in self.replicas.iter().filter(|r| r.health == Health::Healthy && r.stopping.is_none()) {
                let Some(s) = self.svcs.get(&r.service) else { continue };
                for (_, ctr) in s.publish.iter().filter(|(a, _)| a == addr) {
                    list.extend(r.published.iter().filter(|(c, _)| c == ctr).map(|(_, host)| SocketAddr::new(self.nodes[r.node].addr.ip(), *host)));
                }
            }
            *b.lock().unwrap() = list;
        }
    }

    fn start(&mut self, service: &str, hash: u64) -> Result<()> {
        let mut req = self.specs.get(&hash).context("old spec gone")?.clone();
        let taken = |n: &String| self.replicas.iter().any(|r| r.name == *n) || self.nodes.iter().any(|nd| nd.names.contains(n));
        req.name = (1..).map(|i| format!("{service}-{i}")).find(|n| !taken(n)).unwrap();
        let loads: Vec<Option<Load>> = (0..self.nodes.len())
            .map(|i| {
                let n = &self.nodes[i];
                let info = n.info.as_ref().filter(|_| n.state == NodeState::Up)?;
                let mine = self.replicas.iter().filter(|r| r.node == i && r.stopping.is_none());
                Some(Load {
                    free_cpus: info.cpus - info.used_cpus,
                    free_memory_mb: info.memory_mb.saturating_sub(info.used_memory_mb),
                    same_service: mine.filter(|r| r.service == service).count(),
                    replicas: info.replicas,
                })
            })
            .collect();
        let i = schedule(&loads, req.cpus, req.memory_mb).with_context(|| format!("no node has room for {} cpus, {} MiB", req.cpus, req.memory_mb))?;
        // shortcut: blocks the loop (heartbeats too) while the agent pulls a new image; pre-pull with `forge pull` on each node for big images.
        let a: AgentRep = self.client.call("POST", self.nodes[i].addr, "/replicas", Some(&req))?;
        println!("forge: {} starting on {} (pid {})", a.req.name, self.nodes[i].addr, a.pid);
        // Count it now: the next start in this pass must see it.
        let info = self.nodes[i].info.as_mut().unwrap();
        (info.used_cpus, info.used_memory_mb, info.replicas) = (info.used_cpus + req.cpus, info.used_memory_mb + req.memory_mb, info.replicas + 1);
        self.nodes[i].names.push(req.name.clone());
        self.replicas.push(Replica { id: self.next_id, node: i, name: req.name, service: service.into(), hash, health: Health::Starting, published: a.published, stopping: None, deleted: false });
        self.next_id += 1;
        Ok(())
    }

    fn write_state(&self) {
        let st = State {
            controller: std::process::id(),
            file: self.file.clone(),
            desired: self.svcs.iter().map(|(n, s)| (n.clone(), (s.replicas, format!("{:016x}", s.hash)))).collect(),
            // shortcut: crash loops are only in the log here; record them when `cluster ps` should show them.
            ..State::default()
        };
        let dir = state_dir(&self.project);
        let tmp = dir.join("state.json.tmp");
        let res = serde_json::to_vec_pretty(&st).map_err(std::io::Error::other).and_then(|b| fs::write(&tmp, b)).and_then(|_| fs::rename(&tmp, dir.join("state.json")));
        if let Err(e) = res {
            eprintln!("forge: write state: {e}");
        }
    }

    /// Stop dependents before their dependencies, each service fully before the next.
    fn shutdown(&mut self) {
        println!("forge: stopping project {}", self.project);
        let mut order: Vec<String> = self.order.iter().rev().cloned().collect();
        order.extend(self.replicas.iter().map(|r| r.service.clone()).filter(|s| !self.order.contains(s)));
        for svc in order {
            let start = Instant::now();
            for r in self.replicas.iter_mut().filter(|r| r.service == svc) {
                r.stopping.get_or_insert(start);
                if !r.deleted {
                    r.deleted = self.client.stop(self.nodes[r.node].addr, &self.project, &r.name).is_ok();
                }
            }
            // The agents SIGKILL after GRACE; a node that stops answering drops its replicas in poll().
            while self.replicas.iter().any(|r| r.service == svc) && start.elapsed() < GRACE + LOST_AFTER + Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(500));
                self.poll();
            }
        }
    }
}

pub fn ps(file: &Path, nodes_file: &Path) -> Result<()> {
    let (_, project) = project(file)?;
    let (client, addrs) = Client::new(nodes_file)?;
    let st = read_state(&project);
    match &st {
        Some(st) => println!("project {project}: controller pid {} {}", st.controller, if alive(st.controller, "cluster") { "running" } else { "gone" }),
        None => println!("project {project}: no controller"),
    }
    println!("{:<22} {:<12} {:>4} {:<14} {:>8} {:<10} {:<18} PORTS", "NODE", "SERVICE", "WANT", "REPLICA", "PID", "STATE", "SPEC");
    for addr in addrs {
        let list = match client.list(addr, &project) {
            Ok(l) => l,
            Err(e) => {
                println!("{addr:<22} unreachable: {e:#}");
                continue;
            }
        };
        for r in list {
            let (want, spec) = st.as_ref().and_then(|s| s.desired.get(&r.req.service).cloned()).unwrap_or((0, String::new()));
            let old = if spec == r.req.spec { "" } else { " (old)" };
            let ports: Vec<String> = r.published.iter().map(|(c, h)| format!("{}:{h}->{c}", addr.ip())).collect();
            println!("{addr:<22} {:<12} {want:>4} {:<14} {:>8} {:<10} {:<18} {}", r.req.service, r.req.name, r.pid, r.health, format!("{}{old}", r.req.spec), ports.join(","));
        }
    }
    Ok(())
}

/// Stop the controller (it stops the replicas in order), then any replica of the project still on a node.
pub fn down(file: &Path, nodes_file: &Path) -> Result<()> {
    let (_, project) = project(file)?;
    let (client, addrs) = Client::new(nodes_file)?;
    if let Some(st) = read_state(&project)
        && alive(st.controller, "cluster")
    {
        let _ = kill(Pid::from_raw(st.controller as i32), Signal::SIGTERM);
        wait_gone(&[(st.controller, "cluster")], Duration::from_secs(60));
    }
    let start = Instant::now();
    let mut unreachable = vec![];
    for addr in addrs {
        loop {
            match client.list(addr, &project) {
                Ok(l) if l.is_empty() => break,
                Ok(l) if start.elapsed() < GRACE + Duration::from_secs(10) => {
                    for r in l.iter().filter(|r| r.health != "stopping") {
                        let _ = client.stop(addr, &project, &r.req.name);
                    }
                    thread::sleep(Duration::from_millis(300));
                }
                Ok(l) => bail!("{} replicas of {project} on {addr} did not stop", l.len()),
                Err(e) => {
                    unreachable.push(format!("{addr} ({e:#})"));
                    break;
                }
            }
        }
    }
    let dir = state_dir(&project);
    if dir.exists() {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    if !unreachable.is_empty() {
        bail!("project {project}: could not reach {}; replicas there may still run", unreachable.join(", "));
    }
    println!("project {project}: down (named volumes are kept on each node)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_a_cluster_leaves_open() {
        let cfg = Config::parse("[services.a]\nimage='x'\ninternet=false\ningress=['b']\n[services.b]\nimage='x'\negress=['a.com']\n[services.c]\nimage='x'\ninternet=false").unwrap();
        let said = |n: &str, at: &str| exposed(n, &cfg.services[n], &[(at.parse().unwrap(), 6379)]).join("\n");
        let a = said("a", "127.0.0.1:1");
        assert!(a.contains("port 6379 of each replica is also open") && a.contains("`ingress` does nothing"), "{a}");
        assert!(said("b", "10.0.0.1:1").contains("`egress` is ignored"));
        assert_eq!(said("c", "10.0.0.1:1"), "");
    }

    fn load(free_cpus: f64, same_service: usize, replicas: usize) -> Option<Load> {
        Some(Load { free_cpus, free_memory_mb: 1024, same_service, replicas })
    }

    #[test]
    fn spreads_then_balances() {
        // Spread a service first, even onto a busier node.
        assert_eq!(schedule(&[load(4.0, 1, 1), load(4.0, 0, 5)], 0.0, 0), Some(1));
        // Then the least loaded; ties go to the first node.
        assert_eq!(schedule(&[load(4.0, 1, 3), load(4.0, 1, 2), load(4.0, 1, 2)], 0.0, 0), Some(1));
        // Placing 3 replicas on 3 empty nodes uses each once.
        let mut nodes = vec![load(4.0, 0, 0); 3];
        let mut placed = vec![];
        for _ in 0..3 {
            let i = schedule(&nodes, 1.0, 64).unwrap();
            let l = nodes[i].as_mut().unwrap();
            (l.same_service, l.replicas, l.free_cpus) = (l.same_service + 1, l.replicas + 1, l.free_cpus - 1.0);
            placed.push(i);
        }
        assert_eq!(placed, [0, 1, 2]);
    }

    #[test]
    fn filters_by_capacity_and_skips_down_nodes() {
        // Node 0 lacks CPU, node 1 is down, node 2 lacks memory: nowhere to go.
        let mem = |m| Some(Load { free_cpus: 8.0, free_memory_mb: m, same_service: 0, replicas: 0 });
        assert_eq!(schedule(&[load(0.5, 0, 0), None, mem(100)], 1.0, 128), None);
        assert_eq!(schedule(&[load(0.5, 0, 0), None, mem(128)], 1.0, 128), Some(2));
        // An exact fit fits, despite float rounding.
        assert_eq!(schedule(&[load(0.1 + 0.2, 0, 0)], 0.3, 0), Some(0));
        assert_eq!(schedule(&[], 0.0, 0), None);
    }
}
