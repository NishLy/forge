//! `forge cluster up|ps|down`: `forge up` across node agents (agent.rs). The same reconcile
//! loop and planner (plan.rs); replicas are placed by [`schedule`] and started over HTTP in TLS (link.rs), and
//! published ports are load-balanced by this controller to the replicas, through their agents: a replica's
//! port is open on its node's loopback only.
//!
//! Recovery:
//! - Each pass polls every agent's `/node` and `/replicas`: that is the heartbeat. A node that
//!   doesn't answer for [`LOST_AFTER`] is marked lost and its replicas are dropped from the observed
//!   state, so the planner starts them again on the remaining nodes. When most nodes stop answering
//!   together, it is the controller that is cut off: it changes nothing until they answer again.
//! - The controller adopts every replica of the project that a node reports on first contact or when it
//!   answers again after being lost (each is labeled with project, service and spec hash). A matching hash
//!   is kept as is, so a restarted controller neither duplicates nor restarts replicas; another hash is an
//!   old spec and is replaced by a rolling update. The planner stops any surplus, healthy replicas last.
//! - A signal ends only the controller; the replicas go on without it. `forge cluster down` stops them.
//!
//! Volumes: a replica with named volumes starts on the node that has their data ([`home`]), or waits for
//! that node. Its old version is stopped first, so two never use a volume at once.
//!
//! Out of scope:
//! - Container-to-container networking across nodes: replicas get no project network (and so no
//!   internet); they are reached only through published ports. `internet`/`egress`/`ingress`/`autoscale` are ignored.
//! - `build =` services: cluster mode needs `image`, pushed to a registry every node can pull from.
//! - Volume data migration: a named volume lives on each node separately, so more replicas of a service
//!   each get their own copy.

use super::agent::{HealthReq, NodeInfo, Rep as AgentRep, StartReq, volumes};
use super::plan::{self, Action, Health, Seen, Want};
use super::link::{self, API, Client, Node as NodeAddr, valid_key};
use super::up::{DRAIN, GRACE, STOP, on_stop};
use super::{State, alive, named_volume, project, wait_gone};
use crate::config::{Config, Service};
use crate::image::data_dir;
use anyhow::{Context, Result, bail};
use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::unistd::Pid;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

/// A node that hasn't answered for this long is lost.
const LOST_AFTER: Duration = Duration::from_secs(15);
/// The most that one failed poll adds to that, however long the pass before it took: so it takes several.
const MISSED: Duration = Duration::from_secs(3);

/// `nodes.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodesFile {
    /// Relative to nodes.toml; the same token for every agent.
    token_file: PathBuf,
    /// `{ addr = "ip:port", key = "sha256:..." }` each ([`NodeAddr`]).
    // shortcut: IPs only, no DNS names; resolve once at load if nodes get names.
    nodes: Vec<toml::Value>,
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

/// The node that one more replica of a service with volumes has to go to: of those that have its volumes but
/// not a replica (`busy`), the last to have used them. Ok(None): any node, as the data is nowhere or all in use.
/// Err: a node that must first say what it has. `held` per node: None = it hasn't said, Some(None) = nothing.
fn home(held: &[Option<Option<u64>>], busy: &[bool]) -> std::result::Result<Option<usize>, usize> {
    let idle = (0..held.len()).filter(|i| !busy[*i]);
    match idle.filter_map(|i| Some((held[i]??, i))).max() {
        Some((_, i)) => Ok(Some(i)),
        None => held.iter().position(Option::is_none).map_or(Ok(None), Err),
    }
}

/// How to reach the agents, and who they are.
fn connect(nodes_file: &Path) -> Result<(Client, Vec<NodeAddr>)> {
    let text = fs::read_to_string(nodes_file).with_context(|| format!("read {}", nodes_file.display()))?;
    let (token_file, nodes) = parse_nodes(&text).with_context(|| format!("in {}", nodes_file.display()))?;
    let tf = std::path::absolute(nodes_file)?.parent().unwrap().join(&token_file);
    let token = fs::read_to_string(&tf).with_context(|| format!("token file {}", tf.display()))?.trim().to_string();
    Ok((Client::new(token), nodes))
}

fn parse_nodes(text: &str) -> Result<(PathBuf, Vec<NodeAddr>)> {
    let nf: NodesFile = toml::from_str(text)?;
    let node = |v: toml::Value| -> Result<NodeAddr> {
        let n: NodeAddr = match v {
            toml::Value::String(addr) => NodeAddr { addr: addr.parse().with_context(|| format!("node {addr:?}"))?, key: None, insecure_http: false },
            v => v.clone().try_into().with_context(|| format!("node {v}"))?,
        };
        let addr = n.addr;
        match (&n.key, n.insecure_http) {
            (Some(k), false) if valid_key(k) => Ok(n),
            (None, true) => Ok(n),
            (Some(k), false) => bail!("node {addr}: key {k:?} is not `sha256:` and 64 hex digits, as `forge agent` prints it"),
            (Some(_), true) => bail!("node {addr}: a `key` is for TLS and `insecure_http` is without; leave one out"),
            (None, false) => bail!(
                "node {addr} has no key, so nothing shows that the token would go to the right agent. Upgrade forge there and restart its agent: \
                 it prints the line to put here, {{ addr = \"{addr}\", key = \"sha256:...\" }}. Its replicas go on meanwhile. \
                 (Without TLS: start it with --insecure-http and write {{ addr = \"{addr}\", insecure_http = true }}.)"
            ),
        }
    };
    Ok((nf.token_file, nf.nodes.into_iter().map(node).collect::<Result<_>>()?))
}

const FAST: Duration = Duration::from_secs(2);
/// A start can pull an image first.
const SLOW: Duration = Duration::from_secs(600);
const NOTHING: Option<&()> = None;

/// A node's answer to the heartbeat; an agent of another version is no use.
fn info(client: &Client, node: &NodeAddr) -> Result<NodeInfo> {
    let i: NodeInfo = client.call(node, "GET", "/node", NOTHING, FAST)?;
    if i.api != API {
        bail!("the agent at {} runs {} forge than this one; use the same version on every machine (its replicas go on while you replace it)", node.addr, if i.api < API { "an older" } else { "a newer" });
    }
    Ok(i)
}

/// This project's replicas on a node.
fn list(client: &Client, node: &NodeAddr, project: &str) -> Result<Vec<AgentRep>> {
    Ok(client.call::<Vec<AgentRep>>(node, "GET", "/replicas", NOTHING, FAST)?.into_iter().filter(|r| r.req.project == project).collect())
}

fn stop(client: &Client, node: &NodeAddr, project: &str, name: &str) -> Result<()> {
    client.call::<serde_json::Value>(node, "DELETE", &format!("/replicas/{project}/{name}"), NOTHING, FAST).map(drop)
}

#[derive(PartialEq)]
enum NodeState {
    /// Not reached yet: its replicas are adopted on first contact.
    New,
    Up,
    /// Missed its heartbeats: its replicas were rescheduled. Adopted again when it answers.
    Lost,
}

struct Node {
    addr: SocketAddr,
    to: NodeAddr,
    state: NodeState,
    /// How long it hasn't answered.
    silent: Duration,
    info: Option<NodeInfo>,
    /// Why it doesn't answer, as last printed.
    trouble: String,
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
    /// The spec whose rollout was aborted, and the one that runs instead.
    aborted: Option<(u64, u64)>,
    /// A replica of this spec ended by itself since the last plan.
    crashed: bool,
    /// What a replica with volumes waits for, as last printed.
    waiting: String,
}

struct Replica {
    id: u64,
    node: usize,
    name: String,
    service: String,
    hash: u64,
    health: Health,
    /// When this controller saw it become healthy.
    healthy_at: Option<Instant>,
    /// (container port, host port on the node).
    published: Vec<(u16, u16)>,
    /// When this controller first saw it.
    since: Instant,
    stopping: Option<Instant>,
    /// DELETE sent.
    deleted: bool,
}

struct Ctl {
    file: PathBuf,
    project: String,
    client: Arc<Client>,
    nodes: Vec<Node>,
    last_poll: Instant,
    /// Most nodes are silent.
    cut_off: bool,
    order: Vec<String>,
    svcs: BTreeMap<String, Svc>,
    /// Start request (`name` empty) of every spec loaded; an aborted rollout starts the old one again.
    specs: HashMap<u64, StartReq>,
    replicas: Vec<Replica>,
    next_id: u64,
    proxies: HashMap<SocketAddr, Backends>,
}

/// Where a published port's connections go: a replica's port on its node, reached through its agent.
type Backends = Arc<Mutex<Vec<(NodeAddr, u16)>>>;

/// Round-robin each connection to a healthy replica, skipping any that refuse (one that just died).
fn proxy(listener: TcpListener, backends: Backends, client: Arc<Client>) {
    for (next, s) in listener.incoming().enumerate() {
        let Ok(s) = s else {
            thread::sleep(Duration::from_millis(100)); // as with no file descriptor left
            continue;
        };
        let (list, client) = (backends.lock().unwrap().clone(), client.clone());
        link::spawn(move || {
            for i in 0..list.len() {
                let (node, port) = &list[(next + i) % list.len()];
                if let Ok(l) = client.tunnel(node, *port) {
                    let _ = link::pump(l, s);
                    return;
                }
            }
        });
    }
}

/// What a service asks to keep closed, or to reach, that a cluster doesn't give it.
fn exposed(name: &str, s: &Service) -> Vec<String> {
    let mut out = vec![];
    if !s.ingress.is_empty() {
        out.push(format!("warning: service {name}: `ingress` does nothing in a cluster, where services reach each other only through published ports"));
    }
    if !s.egress.is_empty() {
        out.push(format!("warning: service {name}: `egress` is ignored: replicas in a cluster reach no outside address at all"));
    } else if s.internet {
        out.push(format!("service {name}: replicas in a cluster have no internet access"));
    }
    out
}

/// Something answers at the node's address, though not as it should. Else it is down or out of reach.
fn answers(e: &anyhow::Error) -> bool {
    e.chain().all(|c| c.downcast_ref::<std::io::Error>().is_none())
}

fn state_dir(project: &str) -> PathBuf {
    data_dir().join("cluster").join(project)
}

fn read_state(project: &str) -> Option<State> {
    serde_json::from_slice(&fs::read(state_dir(project).join("state.json")).ok()?).ok()
}

/// Left by `forge apply`: the controller loads the services file again when it finds it.
pub fn apply_marker(project: &str) -> PathBuf {
    state_dir(project).join("apply")
}

pub fn running(project: &str) -> bool {
    read_state(project).is_some_and(|st| alive(st.controller, "cluster"))
}

pub fn up(file: &Path, nodes_file: &Path) -> Result<()> {
    let (_, project) = project(file)?;
    if let Some(st) = read_state(&project)
        && alive(st.controller, "cluster")
    {
        bail!("project {project} is already up (controller pid {})", st.controller);
    }
    let (client, addrs) = connect(nodes_file)?;
    // Now, and not as a node that is down: then its replicas would be started elsewhere.
    for node in &addrs {
        if let Err(e) = info(&client, node)
            && answers(&e)
        {
            return Err(e.context(format!("node {}; nothing was changed", node.addr)));
        }
    }
    crate::fwd::raise_nofile();
    fs::create_dir_all(state_dir(&project))?;
    for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        unsafe { signal(sig, SigHandler::Handler(on_stop)) }?;
    }
    let now = Instant::now();
    let mut c = Ctl {
        file: std::path::absolute(file)?,
        project,
        client: Arc::new(client),
        nodes: addrs.into_iter().map(|to| Node { addr: to.addr, to, state: NodeState::New, silent: Duration::ZERO, info: None, trouble: String::new(), names: vec![] }).collect(),
        last_poll: now,
        cut_off: false,
        order: vec![],
        svcs: BTreeMap::new(),
        specs: HashMap::new(),
        replicas: vec![],
        next_id: 1,
        proxies: HashMap::new(),
    };
    let _ = fs::remove_file(apply_marker(&c.project)); // starting reads the file anyway
    c.load()?;
    println!("forge: project {} up on {} nodes; `forge cluster down` stops it, Ctrl-C only this controller", c.project, c.nodes.len());
    while !STOP.load(Ordering::Relaxed) {
        c.poll();
        c.reload_if_asked();
        c.reconcile();
        c.write_state();
        thread::sleep(Duration::from_secs(1));
    }
    println!("forge: controller stopped; the replicas keep running, without their published ports, until `forge cluster up` or `forge cluster down`");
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
            let mut publish: Vec<(SocketAddr, u16)> = vec![];
            for p in &s.ports {
                match crate::parse_port(p).with_context(|| format!("service {name}"))? {
                    // shortcut: agents carry TCP connections only; give them datagrams too if a cluster needs UDP.
                    (_, _, true) => bail!("service {name}: port {p:?}: cluster mode publishes TCP ports only"),
                    (addr, ctr, false) => publish.push((addr, ctr)),
                }
            }
            for w in exposed(name, s) {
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
                cap_add: s.cap_add.clone(),
                pids: s.pids,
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
                    let c = self.client.clone();
                    thread::spawn(move || proxy(l, b, c));
                }
            }
            let old = self.svcs.get(name);
            // A changed service starts afresh: the edit may be the fix.
            let same = old.filter(|o| o.hash == hash);
            self.specs.insert(hash, req);
            let svc = Svc {
                hash,
                replicas: s.replicas,
                depends_on: s.depends_on.clone(),
                publish,
                fails: same.map_or(0, |o| o.fails),
                next_start: same.map_or(now, |o| o.next_start),
                aborted: same.and_then(|o| o.aborted),
                crashed: same.is_some_and(|o| o.crashed),
                waiting: String::new(),
            };
            svcs.insert(name.clone(), svc);
        }
        self.svcs = svcs;
        self.order = order;
        Ok(())
    }

    fn reload_if_asked(&mut self) {
        if fs::remove_file(apply_marker(&self.project)).is_err() {
            return;
        }
        match self.load() {
            Ok(()) => println!("forge: reloaded {}", self.file.display()),
            Err(e) => eprintln!("forge: {e:#}; keeping the previous config"),
        }
    }

    /// Heartbeat every node and fold its replica list into the observed state.
    fn poll(&mut self) {
        let now = Instant::now();
        let missed = (now - self.last_poll).min(MISSED);
        self.last_poll = now;
        for i in 0..self.nodes.len() {
            let addr = self.nodes[i].addr;
            let to = &self.nodes[i].to;
            let got = info(&self.client, to).and_then(|info| Ok((info, list(&self.client, to, &self.project)?)));
            let (info, list) = match got {
                Ok(v) => v,
                Err(e) => {
                    let n = &mut self.nodes[i];
                    n.silent += missed;
                    let e = format!("{e:#}");
                    if n.trouble != e {
                        println!("forge: node {addr}: {e}");
                        n.trouble = e;
                    }
                    continue;
                }
            };
            let n = &mut self.nodes[i];
            n.trouble.clear();
            if n.state != NodeState::Up {
                println!("forge: node {} ({addr}) {}", info.name, if n.state == NodeState::Lost { "is back" } else { "up" });
            }
            (n.state, n.silent, n.info, n.names) = (NodeState::Up, Duration::ZERO, Some(info), list.iter().map(|r| r.req.name.clone()).collect());

            // Ours that the agent no longer lists have exited.
            let svcs = &mut self.svcs;
            self.replicas.retain(|r| {
                if r.node != i || list.iter().any(|a| a.req.name == r.name) {
                    return true;
                }
                match (r.stopping, svcs.get_mut(&r.service)) {
                    (Some(_), _) => println!("forge: {} stopped", r.name),
                    (None, Some(s)) => {
                        s.crashed |= r.hash == s.hash;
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
                        if health == Health::Healthy {
                            r.healthy_at = Some(now);
                        }
                    }
                    r.published = a.published;
                } else if let Ok(hash) = u64::from_str_radix(&a.req.spec, 16) {
                    let stopping = (a.health == "stopping").then_some(now);
                    let old = if self.svcs.get(&a.req.service).is_some_and(|s| s.hash == hash) { "" } else { " (old spec)" };
                    println!("forge: adopted {} on {addr} (pid {}){old}", a.req.name, a.pid);
                    let healthy_at = (health == Health::Healthy).then_some(now);
                    self.replicas.push(Replica { id: self.next_id, node: i, name: a.req.name, service: a.req.service, hash, health, healthy_at, published: a.published, since: now, stopping, deleted: stopping.is_some() });
                    self.next_id += 1;
                }
            }
        }

        let known: Vec<&Node> = self.nodes.iter().filter(|n| n.state != NodeState::Lost).collect();
        let silent = known.iter().filter(|n| !n.silent.is_zero()).count();
        let late = known.iter().any(|n| n.silent >= LOST_AFTER);
        let cut_off = late && silent * 2 > known.len();
        if cut_off != self.cut_off {
            self.cut_off = cut_off;
            println!("forge: {}", if cut_off { format!("{silent} of {} nodes don't answer; changing nothing until most do", known.len()) } else { "most nodes answer again".into() });
        }
        if cut_off {
            return;
        }
        for (i, n) in self.nodes.iter_mut().enumerate().filter(|(_, n)| n.state != NodeState::Lost && n.silent >= LOST_AFTER) {
            n.state = NodeState::Lost;
            let before = self.replicas.len();
            self.replicas.retain(|r| r.node != i);
            println!("forge: node {} lost (no answer); rescheduling its {} replicas", n.addr, before - self.replicas.len());
        }
    }

    fn reconcile(&mut self) {
        let now = Instant::now();
        for (n, s) in &mut self.svcs {
            let running = s.aborted.map_or(s.hash, |a| a.1);
            let well = |r: &&Replica| r.service == *n && r.hash == running && r.stopping.is_none() && r.health == Health::Healthy && now - r.since >= plan::STABLE;
            if self.replicas.iter().filter(well).count() >= s.replicas as usize {
                (s.fails, s.next_start) = (0, s.next_start.min(now));
            }
        }
        let desired: Vec<(String, Want)> = self
            .order
            .iter()
            .map(|n| {
                let s = &self.svcs[n];
                let (aborted, good) = s.aborted.unzip();
                (n.clone(), Want { replicas: s.replicas, hash: s.hash, depends_on: s.depends_on.clone(), can_start: now >= s.next_start, aborted, good, crashed: s.crashed })
            })
            .collect();
        let seen: Vec<Seen> = self
            .replicas
            .iter()
            .filter(|r| r.stopping.is_none())
            .map(|r| {
                // The agent doesn't say how many checks failed since, so only the time counts here.
                let window = self.specs.get(&r.hash).map_or(plan::SETTLE, |q| plan::settle(Duration::from_secs(q.check.interval_secs), q.check.retries));
                Seen { id: r.id, service: r.service.clone(), hash: r.hash, health: r.health, settled: r.healthy_at.is_some_and(|t| now - t >= window) }
            })
            .collect();
        // A node not heard from yet may run some of what would be started.
        let hold = self.cut_off || self.nodes.iter().any(|n| n.state == NodeState::New);
        if !hold {
            // This plan sees them; one that ends while the controller holds waits for the next.
            self.svcs.values_mut().for_each(|s| s.crashed = false);
        }
        for a in if hold { vec![] } else { plan::plan(&desired, &seen) } {
            if STOP.load(Ordering::Relaxed) {
                return;
            }
            match a {
                Action::Start { service, hash } => {
                    let res = if self.has_room_for_volumes(&service, hash) { self.start(&service, hash) } else { self.stop_first(&service, hash) };
                    if let Err(e) = res {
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
                    println!("forge: rollout of {service} aborted: the new spec crashed or never became healthy; keeping the old one until the file changes");
                    // The replica whose spec the planner goes on with.
                    let old = self.replicas.iter().find(|r| r.service == service && r.hash != hash && r.stopping.is_none() && r.health != Health::Unhealthy).unwrap();
                    let good = old.hash;
                    self.svcs.get_mut(&service).unwrap().aborted = Some((hash, good));
                }
            }
        }
        // Out of the load balancer first; the agent gets the stop once in-flight requests are done.
        for r in self.replicas.iter_mut().filter(|r| !r.deleted && r.stopping.is_some_and(|s| now - s >= DRAIN)) {
            match stop(&self.client, &self.nodes[r.node].to, &self.project, &r.name) {
                Ok(()) => r.deleted = true,
                Err(e) => eprintln!("forge: stop {}: {e:#}", r.name),
            }
        }
        for (addr, b) in &self.proxies {
            let mut list = vec![];
            for r in self.replicas.iter().filter(|r| r.health == Health::Healthy && r.stopping.is_none()) {
                let Some(s) = self.svcs.get(&r.service) else { continue };
                for (_, ctr) in s.publish.iter().filter(|(a, _)| a == addr) {
                    list.extend(r.published.iter().filter(|(c, _)| c == ctr).map(|(_, host)| (self.nodes[r.node].to.clone(), *host)));
                }
            }
            *b.lock().unwrap() = list;
        }
    }

    /// Whether one more replica may start: one with volumes only once the one it replaces is gone.
    fn has_room_for_volumes(&self, service: &str, hash: u64) -> bool {
        let running = self.replicas.iter().filter(|r| r.service == service).count();
        running < self.svcs[service].replicas as usize || self.specs.get(&hash).is_none_or(|s| s.volumes.is_empty())
    }

    /// Make room for a replica with volumes: stop the oldest one of another spec, unless one is stopping already.
    fn stop_first(&mut self, service: &str, hash: u64) -> Result<()> {
        let mine = || self.replicas.iter().filter(|r| r.service == service);
        let Some(old) = mine().filter(|r| r.hash != hash).min_by_key(|r| r.id).filter(|_| mine().all(|r| r.stopping.is_none())) else { return Ok(()) };
        let (id, node) = (old.id, &self.nodes[old.node].to);
        // Its successor's image first, or a wrong name would leave the service down: asked to start a name that is taken, the agent pulls and then answers 409.
        let req = StartReq { name: old.name.clone(), ..self.specs.get(&hash).context("old spec gone")?.clone() };
        if let Err(e) = self.client.call::<AgentRep>(node, "POST", "/replicas", Some(&req), SLOW)
            && !e.to_string().contains("HTTP 409")
        {
            return Err(e);
        }
        let old = self.replicas.iter_mut().find(|r| r.id == id).unwrap();
        println!("forge: stopping {} before its new version starts, as both use its volumes", old.name);
        old.stopping = Some(Instant::now());
        Ok(())
    }

    fn start(&mut self, service: &str, hash: u64) -> Result<()> {
        let mut req = self.specs.get(&hash).context("old spec gone")?.clone();
        let taken = |n: &String| self.replicas.iter().any(|r| r.name == *n) || self.nodes.iter().any(|nd| nd.names.contains(n));
        req.name = (1..).map(|i| format!("{service}-{i}")).find(|n| !taken(n)).unwrap();
        let vols = volumes(&req);
        let mut only = None;
        if !vols.is_empty() {
            let held: Vec<Option<Option<u64>>> = self
                .nodes
                .iter()
                .map(|n| n.info.as_ref().and_then(|i| i.volumes.as_ref()).map(|has| vols.iter().filter_map(|v| has.get(v).copied()).max()))
                .collect();
            let busy: Vec<bool> = (0..self.nodes.len()).map(|i| self.replicas.iter().any(|r| r.node == i && r.service == service)).collect();
            let waiting = match home(&held, &busy) {
                Err(i) => format!("node {} to say which volumes it has (it is down, or its forge is too old; take it out of the nodes file if it is gone for good)", self.nodes[i].addr),
                Ok(Some(i)) if self.nodes[i].state != NodeState::Up => format!("node {}, which has its volumes", self.nodes[i].addr),
                Ok(i) => {
                    only = i;
                    String::new()
                }
            };
            let s = self.svcs.get_mut(service).unwrap();
            if s.waiting != waiting {
                if !waiting.is_empty() {
                    println!("forge: {service} waits for {waiting}");
                }
                s.waiting = waiting;
            }
            if !s.waiting.is_empty() {
                return Ok(());
            }
        }
        let loads: Vec<Option<Load>> = (0..self.nodes.len())
            .map(|i| {
                let n = &self.nodes[i];
                let info = n.info.as_ref().filter(|_| n.state == NodeState::Up && only.is_none_or(|o| o == i))?;
                let mine = self.replicas.iter().filter(|r| r.node == i && r.stopping.is_none());
                Some(Load {
                    free_cpus: info.cpus - info.used_cpus,
                    free_memory_mb: info.memory_mb.saturating_sub(info.used_memory_mb),
                    same_service: mine.filter(|r| r.service == service).count(),
                    replicas: info.replicas,
                })
            })
            .collect();
        let i = schedule(&loads, req.cpus, req.memory_mb).with_context(|| {
            let who = only.map_or("no node has room".into(), |o| format!("node {}, which has its volumes, has no room", self.nodes[o].addr));
            format!("{who} for {} cpus, {} MiB", req.cpus, req.memory_mb)
        })?;
        // shortcut: blocks the loop (heartbeats too) while the agent pulls a new image; pre-pull with `forge pull` on each node for big images.
        let a: AgentRep = self.client.call(&self.nodes[i].to, "POST", "/replicas", Some(&req), SLOW)?;
        println!("forge: {} starting on {} (pid {})", a.req.name, self.nodes[i].addr, a.pid);
        // Count it now: the next start in this pass must see it.
        let info = self.nodes[i].info.as_mut().unwrap();
        (info.used_cpus, info.used_memory_mb, info.replicas) = (info.used_cpus + req.cpus, info.used_memory_mb + req.memory_mb, info.replicas + 1);
        if let Some(v) = &mut info.volumes {
            v.extend(vols.into_iter().map(|v| (v, a.started)));
        }
        self.nodes[i].names.push(req.name.clone());
        self.replicas.push(Replica { id: self.next_id, node: i, name: req.name, service: service.into(), hash, health: Health::Starting, healthy_at: None, published: a.published, since: Instant::now(), stopping: None, deleted: false });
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
}

pub fn ps(file: &Path, nodes_file: &Path) -> Result<()> {
    let (_, project) = project(file)?;
    let (client, addrs) = connect(nodes_file)?;
    let st = read_state(&project);
    match &st {
        Some(st) => println!("project {project}: controller pid {} {}", st.controller, if alive(st.controller, "cluster") { "running" } else { "gone" }),
        None => println!("project {project}: no controller"),
    }
    println!("{:<22} {:<12} {:>4} {:<14} {:>8} {:<10} {:<18} PORTS", "NODE", "SERVICE", "WANT", "REPLICA", "PID", "STATE", "SPEC");
    for node in addrs {
        let addr = node.addr;
        let list = match list(&client, &node, &project) {
            Ok(l) => l,
            Err(e) => {
                println!("{addr:<22} unreachable: {e:#}");
                continue;
            }
        };
        for r in list {
            let (want, spec) = st.as_ref().and_then(|s| s.desired.get(&r.req.service).cloned()).unwrap_or((0, String::new()));
            let old = if spec == r.req.spec { "" } else { " (old)" };
            let ports: Vec<String> = r.published.iter().map(|(c, h)| format!("127.0.0.1:{h}->{c}")).collect();
            println!("{addr:<22} {:<12} {want:>4} {:<14} {:>8} {:<10} {:<18} {}", r.req.service, r.req.name, r.pid, r.health, format!("{}{old}", r.req.spec), ports.join(","));
        }
    }
    Ok(())
}

/// Stop the controller, then every replica of the project on the nodes: dependents before their dependencies,
/// each service fully before the next (all at once if the file doesn't say).
pub fn down(file: &Path, nodes_file: &Path) -> Result<()> {
    let (_, project) = project(file)?;
    let (client, addrs) = connect(nodes_file)?;
    if let Some(st) = read_state(&project)
        && alive(st.controller, "cluster")
    {
        let _ = kill(Pid::from_raw(st.controller as i32), Signal::SIGTERM);
        if !wait_gone(&[(st.controller, "cluster")], Duration::from_secs(60)) {
            bail!("the controller (pid {}) is still starting a replica, maybe pulling its image; try again when that is done", st.controller);
        }
    }
    let cfg = Config::load(file).ok();
    let order = cfg.as_ref().and_then(|c| c.start_order().ok()).unwrap_or_default();
    let turn = |r: &AgentRep| order.iter().rev().position(|s| *s == r.req.service).map_or(0, |i| i + 1);
    let (mut now, mut start) = (0, Instant::now());
    let mut unreachable = BTreeMap::new();
    loop {
        let mut left = vec![];
        for node in &addrs {
            if unreachable.contains_key(&node.addr) {
                continue;
            }
            match list(&client, node, &project) {
                Ok(l) => left.extend(l.into_iter().map(|r| (node, r))),
                Err(e) => drop(unreachable.insert(node.addr, format!("{} ({e:#})", node.addr))),
            }
        }
        let Some(next) = left.iter().map(|(_, r)| turn(r)).min() else { break };
        if next != now {
            (now, start) = (next, Instant::now());
        }
        if start.elapsed() > GRACE + Duration::from_secs(10) {
            bail!("{} replicas of {project} did not stop", left.len());
        }
        for (node, r) in left.iter().filter(|(_, r)| turn(r) == now && r.health != "stopping") {
            let _ = stop(&client, node, &project, &r.req.name);
        }
        thread::sleep(Duration::from_millis(300));
    }
    let dir = state_dir(&project);
    if dir.exists() {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    if !unreachable.is_empty() {
        bail!("project {project}: could not reach {}; replicas there may still run", unreachable.into_values().collect::<Vec<_>>().join(", "));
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
        let said = |n: &str| exposed(n, &cfg.services[n]).join("\n");
        assert!(said("a").contains("`ingress` does nothing"));
        assert!(said("b").contains("`egress` is ignored"));
        assert_eq!(said("c"), "");
    }

    #[test]
    fn a_node_needs_a_key() {
        let parse = |nodes: &str| parse_nodes(&format!("token_file = 't'\nnodes = [{nodes}]")).map(|n| n.1).map_err(|e| format!("{e:#}"));
        let e = parse("'10.0.0.5:7700'").unwrap_err();
        assert!(e.contains("restart its agent") && e.contains(r#"{ addr = "10.0.0.5:7700", key = "sha256:...""#), "{e}");
        assert!(parse("{ addr = '10.0.0.5:7700' }").unwrap_err().contains("has no key"));
        assert!(parse("{ addr = '10.0.0.5:7700', key = 'sha256:12' }").unwrap_err().contains("64 hex digits"));
        let key = format!("sha256:{}", "ab".repeat(32));
        assert!(parse(&format!("{{ addr = '10.0.0.5:7700', key = '{key}', insecure_http = true }}")).is_err());
        assert!(parse("{ addr = '10.0.0.5:7700', kee = 'x' }").is_err());
        let ok = parse(&format!("{{ addr = '10.0.0.5:7700', key = '{key}' }}, {{ addr = '10.0.0.6:1', insecure_http = true }}")).unwrap();
        assert_eq!((ok[0].key.as_ref(), ok[1].insecure_http), (Some(&key), true));
    }

    fn load(free_cpus: f64, same_service: usize, replicas: usize) -> Option<Load> {
        Some(Load { free_cpus, free_memory_mb: 1024, same_service, replicas })
    }

    /// A controller of service `db` (2 replicas of spec 7), with a node per address.
    fn ctl(nodes: &[&str]) -> Ctl {
        let now = Instant::now();
        let at = |a: &&str| NodeAddr { addr: a.parse().unwrap(), key: None, insecure_http: true };
        let node = |a: &&str| Node { addr: at(a).addr, to: at(a), state: NodeState::Up, silent: Duration::ZERO, info: None, trouble: String::new(), names: vec![] };
        let db = Svc { hash: 7, replicas: 1, depends_on: vec![], publish: vec![], fails: 6, next_start: now + Duration::from_secs(30), aborted: None, crashed: false, waiting: String::new() };
        Ctl {
            file: PathBuf::new(),
            project: "p".into(),
            client: Arc::new(Client::new(String::new())),
            nodes: nodes.iter().map(node).collect(),
            last_poll: now,
            cut_off: false,
            order: vec!["db".into()],
            svcs: [("db".to_string(), db)].into(),
            specs: HashMap::new(),
            replicas: vec![replica(1, 7, now)],
            next_id: 2,
            proxies: HashMap::new(),
        }
    }

    /// Replica `db-<id>` of spec `hash`, healthy since `at`.
    fn replica(id: u64, hash: u64, at: Instant) -> Replica {
        Replica { id, node: 0, name: format!("db-{id}"), service: "db".into(), hash, health: Health::Healthy, healthy_at: Some(at), published: vec![], since: at, stopping: None, deleted: false }
    }

    // The service's next start is 30s away in `ctl`, so these plans start nothing and need no agent.
    #[test]
    fn a_new_replica_settles_before_an_old_one_goes() {
        let mut c = ctl(&["127.0.0.1:1"]);
        c.svcs.get_mut("db").unwrap().hash = 9;
        c.replicas.push(replica(2, 9, Instant::now()));
        c.reconcile();
        assert!(c.replicas[0].stopping.is_none(), "healthy, but not for long");
        c.replicas[1].healthy_at = Instant::now().checked_sub(plan::SETTLE);
        c.reconcile();
        assert!(c.replicas[0].stopping.is_some() && c.replicas[1].stopping.is_none());
    }

    #[test]
    fn a_crash_during_a_rollout_keeps_the_old_spec() {
        let mut c = ctl(&["127.0.0.1:1"]);
        let db = c.svcs.get_mut("db").unwrap();
        // The file wants spec 9, and its replica has just ended.
        (db.hash, db.crashed) = (9, true);
        c.reconcile();
        assert_eq!(c.svcs["db"].aborted, Some((9, 7)));
        assert!(!c.svcs["db"].crashed && c.replicas[0].stopping.is_none());
    }

    #[test]
    fn forgets_failures_after_a_stable_minute() {
        let mut c = ctl(&["127.0.0.1:1"]);
        c.reconcile();
        assert_eq!(c.svcs["db"].fails, 6, "healthy, but not for long");
        c.replicas[0].since = Instant::now().checked_sub(plan::STABLE).unwrap();
        c.reconcile();
        assert_eq!(c.svcs["db"].fails, 0);
        assert!(c.svcs["db"].next_start <= Instant::now());
    }

    /// Nothing listens on these ports.
    #[test]
    fn loses_a_node_slowly_and_never_most_of_them() {
        let mut c = ctl(&["127.0.0.1:1", "127.0.0.1:2"]);
        // However long the pass before took, one missed poll isn't enough.
        c.last_poll = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
        c.poll();
        assert!(c.nodes.iter().all(|n| n.silent == MISSED));
        // All silent for long enough: the controller is cut off.
        c.nodes.iter_mut().for_each(|n| n.silent = LOST_AFTER);
        c.poll();
        assert!(c.cut_off && c.nodes.iter().all(|n| n.state == NodeState::Up));
        assert_eq!(c.replicas.len(), 1);
        // One silent node among those known is lost, unless it is the only one.
        c.nodes[0].silent = Duration::ZERO;
        c.nodes[0].state = NodeState::Lost;
        c.poll();
        assert!(c.cut_off);
    }

    #[test]
    fn volumes_decide_the_node() {
        let (unknown, none, at) = (None, Some(None), |t| Some(Some(t)));
        assert_eq!(home(&[none, none], &[false; 2]), Ok(None), "new service: anywhere");
        assert_eq!(home(&[none, at(5)], &[false; 2]), Ok(Some(1)));
        assert_eq!(home(&[at(9), at(5)], &[false; 2]), Ok(Some(0)), "the copy used last");
        assert_eq!(home(&[at(9), at(5)], &[true, false]), Ok(Some(1)), "each replica has its own");
        assert_eq!(home(&[at(9), none], &[true, false]), Ok(None), "one replica more than copies");
        assert_eq!(home(&[none, unknown], &[false; 2]), Err(1), "it may have the data");
        assert_eq!(home(&[at(0), unknown], &[false; 2]), Ok(Some(0)));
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
