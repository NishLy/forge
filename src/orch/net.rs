//! The project network. A `forge net` holder owns its namespaces; this side keeps the containers'
//! /etc/hosts and the holder's firewall in step with the running containers, answers their DNS, and
//! relays their internet TCP: all of it with pasta missing, only for `egress`-restricted services with it.
//!
//! Each container hangs off the holder on its own veth (`fc<pid of its forge run>`), so every packet,
//! container to container included, passes the holder's nftables ruleset, which we regenerate whole.

use super::keep::Kept;
use super::{alive, state_dir};
use crate::config::{Egress, Service};
use crate::linux::{GATEWAY, RELAY_PORT, splice};
use anyhow::{Context, Result, bail};
use nix::sys::socket::{ControlMessageOwned, MsgFlags, getsockopt, recvmsg, sockopt};
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::waitpid;
use nix::unistd::Pid;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const PROJECT_NET: &str = "10.88.0.0/16";
/// The part of it for services' virtual addresses, from host number `FIRST_VIP` on.
const VIP_NET: &str = "10.88.240.0/20";
const FIRST_VIP: u32 = 0xf000;
/// How many containers `net_addr` has room for.
pub const NET_ADDRS: u32 = FIRST_VIP - 2;

/// A service's network rules, from forge.toml. The default (a service we no longer know) is closed.
#[derive(Clone, Default)]
pub struct Policy {
    pub internet: bool,
    pub egress: Vec<Egress>,
    pub ingress: Vec<String>,
}

impl Policy {
    pub fn of(s: &Service) -> Result<Policy> {
        Ok(Policy { internet: s.internet, egress: s.egress.iter().map(|e| Egress::parse(e)).collect::<Result<_>>()?, ingress: s.ingress.clone() })
    }
}

/// A container on the network.
pub struct Member {
    pub name: String,
    pub service: String,
    /// Pid of its `forge run`, which names its link: `fc<pid>`.
    pub run_pid: u32,
    pub addr: Ipv4Addr,
    /// Takes the connections made to its service's name (healthy and not stopping).
    pub serving: bool,
}

/// What the relays know about the container at an address.
struct Peer {
    name: String,
    link: String,
    policy: Policy,
    /// Address -> the names DNS gave it under, for name rules.
    // shortcut: kept for the container's life, TTLs ignored; expire entries if long-lived containers resolve a lot.
    resolved: Resolved,
    /// Names that DNS refused it because of its `egress`: each is logged once.
    denied: Vec<String>,
    /// The project's own names, which every container may ask for.
    own: Arc<Vec<String>>,
}

/// So many refused names are logged per container: one that tunnels through DNS makes up new ones all the time.
const DENIED: usize = 50;

/// Service -> the address its name stands for, whichever replicas serve it.
pub type Vips = BTreeMap<String, Ipv4Addr>;
pub type Resolved = HashMap<Ipv4Addr, Vec<String>>;
type Peers = Arc<Mutex<HashMap<Ipv4Addr, Peer>>>;

pub struct Net {
    holder: u32,
    /// Leave it running: the next controller takes it over.
    pub stays: bool,
    /// pasta's pid when it gives the holder internet; else every internet connection goes through our relay.
    pasta: Option<u32>,
    hosts: PathBuf,
    resolv: PathBuf,
    hosts_text: String,
    rules_text: String,
    /// Empty in `dev`, where a service is one container with an address that stays.
    vips: Vips,
    peers: Peers,
    /// The relay's and DNS's sockets until the first `update`, so that nobody is refused for being unknown yet.
    idle: Option<(TcpListener, UdpSocket)>,
}

impl Net {
    /// `kind` keeps `dev`'s and `up`'s files apart in the project's state dir.
    pub fn start(project: &str, kind: &str) -> Result<Net> {
        Net::open(project, kind, &Kept::default())
    }

    /// The same for a controller, whose keeper gets the sockets.
    pub fn open(project: &str, kind: &str, kept: &Kept) -> Result<Net> {
        let dir = state_dir(project);
        fs::create_dir_all(&dir)?;
        let (ours, theirs) = UnixStream::pair()?;
        let holder = Command::new(crate::exe())
            .arg("net")
            .args(kept.on().then_some("--keep"))
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(theirs)))
            .process_group(0) // Ctrl-C is ours to handle; the network goes last
            .spawn()
            .context("start network holder")?;
        let (relay, dns) = receive_sockets(&ours).context("network holder failed (see its error above)")?;
        kept.send("relay", Some(&relay));
        kept.send("dns", Some(&dns));
        let pasta = std::env::var_os("FORGE_NO_PASTA").is_none().then(|| start_pasta(holder.id(), &dir.join(format!("{kind}.pasta.pid")))).flatten();
        eprintln!("forge: internet via {}", if pasta.is_some() { "pasta" } else { "the built-in relay (TCP and DNS only)" });
        fs::write(dir.join(format!("{kind}.resolv")), format!("nameserver {GATEWAY}\n"))?;
        let mut net = Net::serve(project, kind, (holder.id(), pasta), relay, dns);
        net.update(&[], &BTreeMap::new())?; // firewall up before the first container
        Ok(net)
    }

    /// Go on with the network of a controller that died, if its holder still runs.
    pub fn adopt(project: &str, kind: &str, (holder, pasta): (u32, Option<u32>), vips: Vips, kept: &mut Kept) -> Option<Net> {
        let (relay, dns) = (kept.get("relay")?, kept.get("dns")?);
        let pasta = pasta.filter(|p| alive(*p, "pasta"));
        if !alive(holder, "net") {
            return None;
        }
        let mut net = Net::serve(project, kind, (holder, pasta), relay.into(), dns.into());
        net.vips = vips;
        net.stays = true; // even if the services file no longer loads: the keeper tries again
        Some(net)
    }

    fn serve(project: &str, kind: &str, (holder, pasta): (u32, Option<u32>), relay: TcpListener, dns: UdpSocket) -> Net {
        let dir = state_dir(project);
        Net {
            holder,
            stays: false,
            pasta,
            hosts: dir.join(format!("{kind}.hosts")),
            resolv: dir.join(format!("{kind}.resolv")),
            hosts_text: "-".into(),
            rules_text: String::new(),
            vips: Vips::new(),
            peers: Arc::default(),
            idle: Some((relay, dns)),
        }
    }

    /// What a container's `net` names to join.
    pub fn holder(&self) -> u32 {
        self.holder
    }

    pub fn pasta(&self) -> Option<u32> {
        self.pasta
    }

    /// Files to mount read-only in a container on the network, and where.
    pub fn files(&self) -> [(&PathBuf, &'static str); 2] {
        [(&self.hosts, "/etc/hosts"), (&self.resolv, "/etc/resolv.conf")]
    }

    /// `run` arguments that put a container on the network at `addr`.
    pub fn args(&self, addr: Ipv4Addr) -> Vec<String> {
        let mut args = vec!["--net".into(), self.holder().to_string(), "--ip".into(), addr.to_string()];
        args.extend(self.files().iter().flat_map(|(f, at)| ["-v".into(), format!("{}:{at}:ro", f.display())]));
        args
    }

    pub fn vips(&self) -> &Vips {
        &self.vips
    }

    /// Give each service a virtual address from the next `update` on. It is never taken back: a client may remember it.
    pub fn add_vips<'a>(&mut self, services: impl Iterator<Item = &'a String>) -> Result<()> {
        for s in services {
            let n = FIRST_VIP + self.vips.len() as u32;
            if self.vips.contains_key(s) {
                continue;
            }
            if n > 0xfffe {
                bail!("no address left for service {s}");
            }
            self.vips.insert(s.clone(), host(n));
        }
        Ok(())
    }

    /// What DNS has told the container at `addr`.
    pub fn resolved(&self, addr: Ipv4Addr) -> Resolved {
        self.peers.lock().unwrap().get(&addr).map(|p| p.resolved.clone()).unwrap_or_default()
    }

    /// The same from an earlier controller; `update` fills in the rest.
    pub fn restore(&self, addr: Ipv4Addr, run_pid: u32, resolved: Resolved) {
        let peer = Peer { name: String::new(), link: format!("fc{run_pid}"), policy: Policy::default(), resolved, denied: vec![], own: Arc::default() };
        self.peers.lock().unwrap().insert(addr, peer);
    }

    /// Bring hosts file, firewall and relays in line with the containers now on the network.
    pub fn update(&mut self, members: &[Member], policies: &BTreeMap<String, Policy>) -> Result<()> {
        let closed = Policy::default();
        let with: Vec<(&Member, &Policy)> = members.iter().map(|m| (m, policies.get(&m.service).unwrap_or(&closed))).collect();

        let mut hosts = String::from("127.0.0.1\tlocalhost\n::1\tlocalhost\n");
        for m in members {
            hosts.push_str(&format!("{}\t{}\n", m.addr, m.name));
        }
        for (service, vip) in &self.vips {
            hosts.push_str(&format!("{vip}\t{service}\n"));
        }
        for m in members.iter().filter(|m| m.serving && !self.vips.contains_key(&m.service)) {
            hosts.push_str(&format!("{}\t{}\n", m.addr, m.service));
        }
        if hosts != self.hosts_text {
            // In place: containers bind-mount this inode.
            // shortcut: a lookup that lands mid-write can see a short file; write to a mounted dir + rename if that bites.
            fs::write(&self.hosts, &hosts).with_context(|| format!("write {}", self.hosts.display()))?;
            self.hosts_text = hosts;
        }

        let own = policies.keys().chain(members.iter().map(|m| &m.name)).map(|n| n.to_ascii_lowercase()).collect();
        let own: Arc<Vec<String>> = Arc::new(own);
        {
            let mut peers = self.peers.lock().unwrap();
            let mut old = std::mem::take(&mut *peers);
            for (m, p) in &with {
                let link = format!("fc{}", m.run_pid);
                let (resolved, denied) = old.remove(&m.addr).filter(|o| o.link == link).map(|o| (o.resolved, o.denied)).unwrap_or_default();
                peers.insert(m.addr, Peer { name: m.name.clone(), link, policy: (*p).clone(), resolved, denied, own: own.clone() });
            }
        }

        if let Some((relay, dns)) = self.idle.take() {
            let peers = self.peers.clone();
            thread::spawn(move || serve_relay(relay, peers));
            let peers = self.peers.clone();
            thread::spawn(move || serve_dns(dns, peers, upstream_resolver("/etc/resolv.conf".into())));
        }

        let host = self.pasta.map(|_| host_addrs().context("list the host's addresses")).transpose()?;
        let rules = ruleset(&with, &self.vips, host.as_deref());
        if rules != self.rules_text {
            self.nft(&rules)?;
            self.rules_text = rules;
        }
        Ok(())
    }

    /// `nft -f -` inside the holder's namespaces.
    fn nft(&self, rules: &str) -> Result<()> {
        let ns = |kind| fs::File::open(format!("/proc/{}/ns/{kind}", self.holder)).context("network holder is gone");
        let (user, net) = (ns("user")?, ns("net")?);
        let (u, n) = (user.as_raw_fd(), net.as_raw_fd());
        let mut cmd = Command::new("nft");
        cmd.args(["-f", "-"]).stdin(Stdio::piped());
        // We just forked: syscalls only.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setns(u, libc::CLONE_NEWUSER) != 0 || libc::setns(n, libc::CLONE_NEWNET) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            })
        };
        let mut child = cmd.spawn().context("run `nft` (install nftables)")?;
        child.stdin.take().context("nft stdin")?.write_all(rules.as_bytes())?;
        let st = child.wait()?;
        if !st.success() {
            bail!("nft rejected the project firewall ({st})");
        }
        Ok(())
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        if self.stays {
            return;
        }
        if let Some(pid) = self.pasta.filter(|p| alive(*p, "pasta")) {
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
        }
        let _ = kill(Pid::from_raw(self.holder as i32), Signal::SIGKILL);
        let _ = waitpid(Pid::from_raw(self.holder as i32), None); // fails for one we took over
        let _ = fs::remove_file(&self.hosts);
        let _ = fs::remove_file(&self.resolv);
    }
}

fn host(n: u32) -> Ipv4Addr {
    Ipv4Addr::from(0x0a58_0000 | n)
}

/// Host number `n` (from 2 on) of the project network 10.88.0.0/16; .0.1 is the holder, the end is for virtual addresses.
pub fn net_addr(n: u32) -> Result<Ipv4Addr> {
    if !(2..FIRST_VIP).contains(&n) {
        bail!("project network is full (host number {n})");
    }
    Ok(host(n))
}

/// The holder's "ready" message carries the relay listener and the DNS socket.
fn receive_sockets(sock: &UnixStream) -> Result<(TcpListener, UdpSocket)> {
    let mut buf = [0u8; 5];
    let mut cmsg = nix::cmsg_space!([RawFd; 2]);
    let mut iov = [io::IoSliceMut::new(&mut buf)];
    let msg = recvmsg::<()>(sock.as_raw_fd(), &mut iov, Some(&mut cmsg), MsgFlags::empty())?;
    let fds: Vec<RawFd> = msg.cmsgs()?.flat_map(|c| if let ControlMessageOwned::ScmRights(f) = c { f } else { vec![] }).collect();
    let bytes = msg.bytes;
    // Own whatever arrived, so nothing leaks on the error path.
    let owned: Vec<OwnedFd> = fds.into_iter().map(|f| unsafe { OwnedFd::from_raw_fd(f) }).collect();
    let [relay, dns]: [OwnedFd; 2] = owned.try_into().ok().filter(|_| bytes == 5).context("no sockets from holder")?;
    Ok((TcpListener::from(relay), UdpSocket::from(dns)))
}

/// Give the holder's namespace internet through pasta, if installed. pasta daemonizes once set up.
fn start_pasta(holder: u32, pidfile: &std::path::Path) -> Option<u32> {
    // No port forwarding either way, and the gateway is not the host's loopback.
    let args = ["--config-net", "--quiet", "--no-map-gw", "-t", "none", "-u", "none", "-T", "none", "-U", "none"];
    match Command::new("pasta").args(args).arg("--pid").arg(pidfile).arg(holder.to_string()).status() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Ok(s) if s.success() => fs::read_to_string(pidfile).ok()?.trim().parse().ok(),
        other => {
            eprintln!("forge: pasta failed ({other:?}); using the built-in relay");
            None
        }
    }
}

/// The holder's whole nftables ruleset for these containers. Fails closed: a link we don't know drops.
/// `host`: with pasta, the host's own addresses.
fn ruleset(members: &[(&Member, &Policy)], vips: &Vips, host: Option<&[Ipv4Addr]>) -> String {
    let pasta = host.is_some();
    let set = |addrs: Vec<Ipv4Addr>| format!("{{ {} }}", addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", "));
    let addrs = |f: &dyn Fn(&Member, &Policy) -> bool| members.iter().filter(|(m, p)| f(m, p)).map(|(m, _)| m.addr).collect::<Vec<_>>();
    let direct = addrs(&|_, p| pasta && p.internet && p.egress.is_empty());
    let relayed = addrs(&|_, p| p.internet && !(pasta && p.egress.is_empty()));

    let mut r = String::from("table inet forge\ndelete table inet forge\ntable inet forge {\n");
    // Each link may only send from its own address: no posing as another service.
    r += " chain guard {\n  type filter hook prerouting priority raw;\n";
    for (m, _) in members {
        r += &format!("  iifname \"fc{}\" ip saddr {} accept\n", m.run_pid, m.addr);
    }
    r += "  iifname \"fc*\" drop\n }\n";
    if !relayed.is_empty() {
        r += &format!(
            " chain nat_in {{\n  type nat hook prerouting priority dstnat;\n  ip saddr {} ip daddr != {PROJECT_NET} meta l4proto tcp redirect to :{RELAY_PORT}\n }}\n",
            set(relayed.clone())
        );
    }
    // A replica that its own service's address leads back to.
    let itself = members.iter().map(|(m, _)| format!("{0} . {0}", m.addr)).collect::<Vec<_>>().join(", ");
    let balanced = !vips.is_empty() && !members.is_empty();
    if balanced {
        // Each connection to a service goes to its next serving replica, and stays there.
        // shortcut: so does a UDP client that keeps its port, even after that replica is gone; delete its conntrack entry if that bites.
        r += " chain vip {\n  type nat hook prerouting priority dstnat;\n";
        for (service, vip) in vips {
            let to = addrs(&|m, _| m.serving && m.service == *service);
            if !to.is_empty() {
                let map = to.iter().enumerate().map(|(i, a)| format!("{i} : {a}")).collect::<Vec<_>>().join(", ");
                r += &format!("  ip daddr {vip} dnat ip to numgen inc mod {} map {{ {map} }}\n", to.len());
            }
        }
        // It would answer itself directly, from an address the connection isn't to: have the answer come through us.
        r += &format!(" }}\n chain hairpin {{\n  type nat hook postrouting priority srcnat;\n  ip saddr . ip daddr {{ {itself} }} masquerade\n }}\n");
        // Still for a virtual address: nobody serves it.
        r += &format!(" chain unserved {{\n  type filter hook prerouting priority filter;\n  ip daddr {VIP_NET} meta l4proto tcp reject with tcp reset\n  ip daddr {VIP_NET} reject\n }}\n");
    }
    if pasta {
        r += &format!(" chain nat_out {{\n  type nat hook postrouting priority srcnat;\n  ip saddr {PROJECT_NET} ip daddr != {PROJECT_NET} masquerade\n }}\n");
    }
    // To the holder itself: DNS for everyone (refused without internet), the relay for relayed containers.
    r += " chain to_holder {\n  type filter hook input priority filter; policy drop;\n  iif lo accept\n  ct state established,related accept\n";
    r += &format!("  ip saddr {PROJECT_NET} udp dport 53 accept\n");
    if !relayed.is_empty() {
        r += &format!("  ip saddr {} tcp dport {RELAY_PORT} accept\n", set(relayed));
    }
    r += " }\n";
    // Through the holder: container to container per `ingress`, and pasta's direct internet.
    r += " chain through {\n  type filter hook forward priority filter; policy drop;\n  ct state established,related accept\n";
    if balanced {
        r += &format!("  ip saddr . ip daddr {{ {itself} }} accept\n"); // whatever its `ingress`
    }
    let mut services: Vec<&str> = members.iter().map(|(m, _)| m.service.as_str()).collect();
    services.sort();
    services.dedup();
    for svc in services {
        let to = addrs(&|m, _| m.service == svc);
        let ingress = &members.iter().find(|(m, _)| m.service == svc).unwrap().1.ingress;
        if ingress.is_empty() {
            r += &format!("  ip daddr {} ip saddr {PROJECT_NET} accept\n", set(to));
        } else {
            let from = addrs(&|m, _| ingress.contains(&m.service));
            if !from.is_empty() {
                r += &format!("  ip daddr {} ip saddr {} accept\n", set(to), set(from));
            }
        }
    }
    if !direct.is_empty() {
        if let Some(h) = host.filter(|h| !h.is_empty()) {
            r += &format!("  ip daddr {} drop\n", set(h.to_vec())); // see `host_addrs`
        }
        r += &format!("  ip saddr {} ip daddr != {PROJECT_NET} accept\n", set(direct));
    }
    r += " }\n}\n";
    r
}

/// Outbound TCP the firewall redirected to us: check the sender's egress rules, then connect from the host.
fn serve_relay(listener: TcpListener, peers: Peers) {
    for conn in listener.incoming().flatten() {
        let peers = peers.clone();
        thread::spawn(move || {
            let (Ok(SocketAddr::V4(src)), Ok(d)) = (conn.peer_addr(), getsockopt(&conn, sockopt::OriginalDst)) else { return };
            let dst = SocketAddrV4::new(Ipv4Addr::from(u32::from_be(d.sin_addr.s_addr)), u16::from_be(d.sin_port));
            let verdict = peers.lock().unwrap().get(src.ip()).map(|p| (p.name.clone(), allowed(p, dst)));
            match verdict {
                Some((_, true)) => {
                    if let Ok(out) = TcpStream::connect_timeout(&dst.into(), Duration::from_secs(10)) {
                        splice(conn, out);
                    }
                }
                Some((name, false)) => {
                    eprintln!("forge: egress denied: {name} -> {dst}");
                    // We accepted before we could check: reset rather than close, so it reads as refused, not an empty reply.
                    let _ = nix::sys::socket::setsockopt(&conn, sockopt::Linger, &libc::linger { l_onoff: 1, l_linger: 0 });
                }
                None => {}
            }
        });
    }
}

/// The host's own IPv4 addresses, now. A container's connection to one would reach the host as if one of its own
/// programs had made it: past its firewall, to whatever listens on every interface.
fn host_addrs() -> nix::Result<Vec<Ipv4Addr>> {
    Ok(nix::ifaddrs::getifaddrs()?.filter_map(|i| Some(i.address?.as_sockaddr_in()?.ip())).collect())
}

fn allowed(p: &Peer, dst: SocketAddrV4) -> bool {
    let ip = *dst.ip();
    // Never back into the project network or onto the host itself through the relay.
    let host = || host_addrs().map_or(true, |h| h.contains(&ip));
    if !p.policy.internet || ip.is_loopback() || ip.is_unspecified() || (u32::from(ip) >> 16) == 0x0a58 || host() {
        return false;
    }
    let names = p.resolved.get(&ip).map_or(&[][..], |v| v.as_slice());
    p.policy.egress.is_empty() || p.policy.egress.iter().any(|e| e.allows(ip, dst.port(), names))
}

/// May the container send this query to the host's resolver? With `egress` rules only for a name they allow, or
/// one of the project's: whoever runs a domain sees the names asked for in it, and they can carry data.
fn may_ask(p: &mut Peer, query: &[u8]) -> bool {
    if !p.policy.internet || p.policy.egress.is_empty() {
        return p.policy.internet;
    }
    let name = question(query).map(|(name, _)| name);
    if name.as_ref().is_some_and(|n| p.own.contains(n) || p.policy.egress.iter().any(|e| e.names(n))) {
        return true;
    }
    let name = name.unwrap_or_else(|| "an unreadable name".into());
    if p.denied.len() < DENIED && !p.denied.contains(&name) {
        eprintln!("forge: egress denied: {} -> DNS for {}", p.name, name.escape_debug());
        p.denied.push(name);
        if p.denied.len() == DENIED {
            eprintln!("forge: egress denied: {} asks for many names; the rest are refused without a word", p.name);
        }
    }
    false
}

/// DNS on the gateway: forwarded to the host's resolver if the container may ask, REFUSED otherwise.
/// Answers are remembered per container, so `egress` name rules can match the addresses they produced.
// shortcut: UDP only; a truncated answer's TCP retry fails. Add TCP on port 53 if large answers matter.
fn serve_dns(sock: UdpSocket, peers: Peers, mut upstream: impl FnMut() -> SocketAddr) {
    let mut buf = [0u8; 1500];
    loop {
        let Ok((n, SocketAddr::V4(src))) = sock.recv_from(&mut buf) else { continue };
        let query = buf[..n].to_vec();
        let forward = peers.lock().unwrap().get_mut(src.ip()).is_some_and(|p| may_ask(p, &query));
        let (Ok(sock), peers) = (sock.try_clone(), peers.clone()) else { continue };
        let upstream = upstream();
        thread::spawn(move || {
            let reply = if forward { ask(&query, upstream).ok() } else { None };
            let Some(reply) = reply.or_else(|| refused(&query)) else { return };
            if let Some((name, ips)) = answers(&reply)
                && let Some(p) = peers.lock().unwrap().get_mut(src.ip())
            {
                for ip in ips {
                    let names = p.resolved.entry(ip).or_default();
                    if !names.contains(&name) {
                        names.push(name.clone());
                    }
                }
            }
            let _ = sock.send_to(&reply, src);
        });
    }
}

/// Where to ask now, according to the host's resolv.conf: read again whenever it has changed, as on a new network.
fn upstream_resolver(conf: PathBuf) -> impl FnMut() -> SocketAddr {
    let stamp = |p: &PathBuf| fs::metadata(p).and_then(|m| Ok((m.ino(), m.len(), m.modified()?))).ok();
    let read = |p: &PathBuf| first_nameserver(&fs::read_to_string(p).unwrap_or_default());
    let mut seen = stamp(&conf);
    let mut addr = read(&conf);
    move || {
        let now = stamp(&conf);
        // Changed this very second: perhaps half written. A later query looks again. The same if it is gone for now.
        if let Some((_, _, changed)) = now
            && now != seen
            && changed.elapsed().map_or(true, |t| t > Duration::from_secs(1))
        {
            addr = read(&conf);
            seen = now;
        }
        addr
    }
}

/// The first IPv4 nameserver in a resolv.conf; like glibc, 127.0.0.1 when there is none.
fn first_nameserver(conf: &str) -> SocketAddr {
    let ip = conf.lines().filter_map(|l| l.trim().strip_prefix("nameserver")).find_map(|a| a.trim().parse::<Ipv4Addr>().ok());
    SocketAddr::from((ip.unwrap_or(Ipv4Addr::LOCALHOST), 53))
}

fn ask(query: &[u8], upstream: SocketAddr) -> io::Result<Vec<u8>> {
    let s = UdpSocket::bind("0.0.0.0:0")?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.send_to(query, upstream)?;
    let mut buf = vec![0u8; 1500];
    let n = s.recv(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// The query turned into a REFUSED answer.
fn refused(query: &[u8]) -> Option<Vec<u8>> {
    let mut r = query.get(..12).map(|_| query.to_vec())?;
    r[2] |= 0x80; // response
    r[3] = (r[3] & 0xf0) | 5; // REFUSED
    Some(r)
}

fn u16_at(msg: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*msg.get(i)?, *msg.get(i + 1)?]))
}

/// The name (lowercase) of a DNS message's only question, and where the question ends.
fn question(msg: &[u8]) -> Option<(String, usize)> {
    if u16_at(msg, 4)? != 1 {
        return None;
    }
    let mut i = 12;
    let mut labels = Vec::new();
    loop {
        let len = *msg.get(i)? as usize;
        i += 1;
        if len == 0 {
            break;
        }
        if len > 63 {
            return None; // questions aren't compressed
        }
        let label = std::str::from_utf8(msg.get(i..i + len)?).ok()?;
        if label.contains('.') {
            return None; // it would read as two labels, and pass for a name in another domain
        }
        labels.push(label.to_ascii_lowercase());
        i += len;
    }
    Some((labels.join("."), i + 4)) // type, class
}

/// The question's name and the A records of a DNS response.
fn answers(msg: &[u8]) -> Option<(String, Vec<Ipv4Addr>)> {
    let (name, mut i) = question(msg)?;
    let mut ips = Vec::new();
    for _ in 0..u16_at(msg, 6)? {
        // Owner name: labels, ended by a zero byte or a 2-byte compression pointer.
        loop {
            let len = *msg.get(i)?;
            if len & 0xc0 == 0xc0 {
                i += 2;
                break;
            }
            i += 1 + len as usize;
            if len == 0 {
                break;
            }
        }
        let (kind, len) = (u16_at(msg, i)?, u16_at(msg, i + 8)? as usize);
        i += 10;
        if kind == 1 && len == 4 {
            let d = msg.get(i..i + 4)?;
            ips.push(Ipv4Addr::new(d[0], d[1], d[2], d[3]));
        }
        i += len;
    }
    Some((name, ips))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_network_addresses() {
        assert_eq!(net_addr(2).unwrap().to_string(), "10.88.0.2");
        assert_eq!(net_addr(258).unwrap().to_string(), "10.88.1.2");
        assert!(net_addr(1).is_err() && net_addr(NET_ADDRS + 1).is_ok() && net_addr(NET_ADDRS + 2).is_err());
    }

    #[test]
    fn reads_dns_answers() {
        // Query for Example.COM, answered by a CNAME (compressed owner) and an A record.
        let mut m = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 2, 0, 0, 0, 0];
        m.extend(b"\x07Example\x03COM\x00\x00\x01\x00\x01");
        m.extend(b"\xc0\x0c\x00\x05\x00\x01\x00\x00\x00\x3c\x00\x06\x03www\xc0\x0c");
        m.extend(b"\x03www\xc0\x0c\x00\x01\x00\x01\x00\x00\x00\x3c\x00\x04\x5d\xb8\xd7\x0e");
        assert_eq!(answers(&m), Some(("example.com".into(), vec![Ipv4Addr::new(93, 184, 215, 14)])));
        assert_eq!(answers(&m[..m.len() - 2]), None);
        let r = refused(&m[..12]).unwrap();
        assert_eq!((r[0], r[2] & 0x80, r[3] & 0x0f), (0x12, 0x80, 5));
    }

    #[test]
    fn asks_upstream_only_for_names_that_egress_allows() {
        let wait = Some(Duration::from_millis(500));
        let upstream = UdpSocket::bind("127.0.0.1:0").unwrap();
        upstream.set_read_timeout(wait).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(wait).unwrap();
        let dns = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.connect(dns.local_addr().unwrap()).unwrap();
        let peers = Peers::default();
        let (p, to) = (peers.clone(), upstream.local_addr().unwrap());
        thread::spawn(move || serve_dns(dns, p, move || to));

        let policy = |rules: &[&str]| {
            let egress = rules.iter().map(|r| Egress::parse(r).unwrap()).collect();
            let own = Arc::new(vec!["db".to_string()]);
            let peer = Peer { name: "app-1".into(), link: String::new(), policy: Policy { internet: true, egress, ..Default::default() }, resolved: Resolved::new(), denied: vec![], own };
            peers.lock().unwrap().insert(Ipv4Addr::LOCALHOST, peer);
        };
        // Does a query for these labels reach the upstream? If not, it is refused.
        let asks = |labels: &[&str]| {
            let mut q = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
            labels.iter().for_each(|l| q.extend([&[l.len() as u8], l.as_bytes()].concat()));
            q.extend([0, 0, 1, 0, 1]);
            client.send(&q).unwrap();
            let mut b = [0u8; 600];
            if let Ok((n, from)) = upstream.recv_from(&mut b) {
                assert_eq!(b[..n], q);
                // www.example.com is a CNAME there: the answer has another name's address.
                b[7] = 2;
                let rr = b"\xc0\x0c\x00\x05\x00\x01\x00\x00\x00\x3c\x00\x07\x04edge\xc0\x0c\x04edge\xc0\x0c\x00\x01\x00\x01\x00\x00\x00\x3c\x00\x04\x05\x06\x07\x08";
                upstream.send_to(&[&b[..n], rr].concat(), from).unwrap();
                assert_eq!(client.recv(&mut b).unwrap(), n + rr.len());
                return true;
            }
            client.recv(&mut b).unwrap();
            assert_eq!((b[0], b[3] & 0xf), (0x12, 5));
            false
        };
        policy(&["www.example.com:443", "*.cdn.net", "10.0.0.0/8"]);
        assert!(asks(&["WWW", "example", "com"]) && asks(&["a", "cdn", "net"]) && asks(&["db"]));
        assert!(allowed(&peers.lock().unwrap()[&Ipv4Addr::LOCALHOST], "5.6.7.8:443".parse().unwrap()), "through the CNAME");
        assert!(!asks(&["secret", "evil", "example"]) && !asks(&["secret", "www", "example", "com"]) && !asks(&["cdn", "net"]));
        assert!(!asks(&["secret.www", "example", "com"]) && !asks(&["www.example", "com"]) && !asks(&["a.cdn", "net"]), "a dot in a label");
        assert!(!asks(&["4", "3", "2", "1", "in-addr", "arpa"]) && !asks(&["api"]));
        assert!(!asks(&["secret", "evil", "example"]));
        assert_eq!(peers.lock().unwrap()[&Ipv4Addr::LOCALHOST].denied.len(), 6, "each name is logged once");
        policy(&["10.0.0.0/8"]);
        assert!(!asks(&["www", "example", "com"]));
        policy(&["0.0.0.0/0:443"]);
        assert!(asks(&["www", "example", "com"]));
        policy(&[]);
        assert!(asks(&["any", "thing"]));
    }

    #[test]
    fn follows_the_hosts_resolver() {
        let conf = std::env::temp_dir().join(format!("forge-resolv-{}", std::process::id()));
        let write = |text: &str, secs| {
            fs::write(&conf, text).unwrap();
            fs::File::options().write(true).open(&conf).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(secs)).unwrap();
        };
        write("", 60); // started before the network was up
        let mut upstream = upstream_resolver(conf.clone());
        assert_eq!(upstream().to_string(), "127.0.0.1:53");
        write("search lan\nnameserver ::1\nnameserver 192.168.1.1\n", 30);
        assert_eq!(upstream().to_string(), "192.168.1.1:53");
        write("nameserver 10.0.0.1", 0); // ... the rest of the line is still to come
        assert_eq!(upstream().to_string(), "192.168.1.1:53");
        write("nameserver 10.0.0.17\n", 5);
        assert_eq!(upstream().to_string(), "10.0.0.17:53");
        fs::remove_file(&conf).unwrap();
        assert_eq!(upstream().to_string(), "10.0.0.17:53");
    }

    #[test]
    fn builds_the_firewall() {
        let m = |name: &str, service: &str, pid, n| Member { name: name.into(), service: service.into(), run_pid: pid, addr: net_addr(n).unwrap(), serving: true };
        let (web, api, db) = (m("web-1", "web", 10, 2), m("api-1", "api", 11, 3), m("db-1", "db", 12, 4));
        let open = Policy { internet: true, ..Default::default() };
        let locked = Policy { internet: true, egress: vec![Egress::parse("example.com:443").unwrap()], ..Default::default() };
        let db_p = Policy { internet: false, ingress: vec!["api".into()], ..Default::default() };
        let all = [(&web, &open), (&api, &locked), (&db, &db_p)];

        let r = ruleset(&all, &Vips::new(), Some(&[Ipv4Addr::new(192, 168, 1, 5)]));
        assert!(r.contains("iifname \"fc11\" ip saddr 10.88.0.3 accept"));
        assert!(r.contains("iifname \"fc*\" drop"));
        assert!(r.contains("ip daddr { 10.88.0.4 } ip saddr { 10.88.0.3 } accept"), "only api reaches db:\n{r}");
        assert!(r.contains("ip daddr { 10.88.0.2 } ip saddr 10.88.0.0/16 accept"));
        assert!(r.contains("ip saddr { 10.88.0.2 } ip daddr != 10.88.0.0/16 accept"), "web goes direct with pasta");
        assert!(r.contains("ip daddr { 192.168.1.5 } drop\n  ip saddr { 10.88.0.2 }"), "but not to the host itself:\n{r}");
        assert!(r.contains("ip saddr { 10.88.0.3 } ip daddr != 10.88.0.0/16 meta l4proto tcp redirect"), "api's egress rules need the relay");
        assert!(r.contains("masquerade"));

        let r = ruleset(&all, &Vips::new(), None);
        assert!(r.contains("ip saddr { 10.88.0.2, 10.88.0.3 } ip daddr != 10.88.0.0/16 meta l4proto tcp redirect"));
        assert!(!r.contains("masquerade") && !r.contains("ip daddr != 10.88.0.0/16 accept"));
        // db has internet off: not relayed, not forwarded
        assert!(!r.contains("10.88.0.4 } ip daddr"));

        // Nobody allowed in yet: no rule, so the forward policy drops.
        let r = ruleset(&[(&db, &db_p)], &Vips::new(), None);
        assert!(!r.contains("ip daddr { 10.88.0.4 }"));

        // Service names: the serving replicas in turn; `api` has none.
        let mut web2 = m("web-2", "web", 13, 5);
        let vips = Vips::from([("api".into(), host(FIRST_VIP)), ("web".into(), host(FIRST_VIP + 1))]);
        let mut api = m("api-1", "api", 11, 3);
        api.serving = false;
        let r = ruleset(&[(&web, &open), (&api, &open), (&web2, &open)], &vips, None);
        assert!(r.contains("ip daddr 10.88.240.1 dnat ip to numgen inc mod 2 map { 0 : 10.88.0.2, 1 : 10.88.0.5 }"), "{r}");
        assert!(!r.contains("ip daddr 10.88.240.0 dnat"));
        web2.serving = false;
        assert!(ruleset(&[(&web, &open), (&web2, &open)], &vips, None).contains("mod 1 map { 0 : 10.88.0.2 }"));
    }

    #[test]
    fn keeps_the_relay_off_the_host() {
        let p = Peer { name: String::new(), link: String::new(), policy: Policy { internet: true, ..Default::default() }, resolved: Resolved::new(), denied: vec![], own: Arc::default() };
        for a in host_addrs().unwrap() {
            assert!(!allowed(&p, SocketAddrV4::new(a, 80)), "the host's {a}");
        }
        assert!(allowed(&p, "93.184.215.14:80".parse().unwrap()));
    }
}
