//! Forwarding for published ports (`forge run -p` and `up`'s load balancer). TCP: a few threads,
//! each an epoll loop over its share of the connections, instead of two threads per connection. The
//! listeners are in every loop's epoll with EPOLLEXCLUSIVE, so a new connection wakes one loop. Sockets are nonblocking; bytes
//! one side can't take yet wait in a buffer of that connection (allocated only while something
//! waits), and reading from the other side pauses until it drains. UDP: see `forward_udp`.

use nix::errno::Errno;
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, SockaddrStorage, bind, connect, setsockopt, socket, sockopt};
use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Where a new connection goes: addresses to try in order; the first that accepts gets it.
pub type Dial = Arc<dyn Fn() -> Vec<SocketAddr> + Send + Sync>;
/// A new UDP client's socket towards the app, connected.
pub type UdpDial = Arc<dyn Fn() -> io::Result<UdpSocket> + Send + Sync>;

/// Event loops per `forward` call: enough to use a few cores, and idle ones only cost a stack.
const LOOPS: usize = 4;

/// Event tokens: listeners have this bit set; connections are `slot << 1 | side`.
const LISTENER: u64 = 1 << 63;
/// Reads per direction per wakeup, so one bulk transfer can't starve the other connections.
const ROUNDS: usize = 16;
/// How long to leave new connections in the queue when none can be accepted, as with no file descriptor left.
const PAUSE: Duration = Duration::from_millis(100);
/// How long an address may take to accept before the next one is tried, as with a node that lost its power. The last
/// one may take as long as the kernel tries: it can be an app that is only busy.
const CONNECT: Duration = Duration::from_secs(3);

/// `up`'s load balancer connects to a replica's forwarder from this address. The forwarder has to accept before it can
/// dial the app, so it tells a client from here, and no other, with one byte (`READY`) that the app accepted too.
const BALANCER: Ipv4Addr = Ipv4Addr::new(127, 102, 119, 100);
const READY: u8 = 6;

/// The soft limit on open files before `raise_nofile`; 0: not raised.
static NOFILE: AtomicU64 = AtomicU64::new(0);

/// Let this process have as many open files as it may: each connection takes two, and the usual soft limit is 1024.
pub fn raise_nofile() {
    let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 && l.rlim_cur < l.rlim_max {
            NOFILE.store(l.rlim_cur, Ordering::Relaxed);
            l.rlim_cur = l.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &l);
        }
    }
}

/// Undo that for a container's command (select() can't take descriptors over 1023). System calls only, for after a fork.
pub fn restore_nofile() {
    let soft = NOFILE.load(Ordering::Relaxed);
    let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    unsafe {
        if soft > 0 && libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 {
            l.rlim_cur = soft;
            libc::setrlimit(libc::RLIMIT_NOFILE, &l);
        }
    }
}

/// Say why a connection was dropped, at most every 10 seconds. Refused is not worth a word: the app isn't listening (yet).
pub fn complain(what: &str, e: &io::Error) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if e.kind() != ErrorKind::ConnectionRefused && last.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
        *last = Some(Instant::now());
        let _ = writeln!(io::stderr(), "forge: {what}: {e}");
    }
}

/// Find out when the other end is gone without a word, instead of holding the connection for ever.
fn keep_alive(s: &impl std::os::fd::AsFd) {
    let _ = (setsockopt(s, sockopt::KeepAlive, &true), setsockopt(s, sockopt::TcpKeepIdle, &60));
}

struct Conn {
    /// 0: the accepted client, 1: upstream.
    s: [TcpStream; 2],
    /// Read from `s[i]`, not yet written to the other side.
    pending: [Vec<u8>; 2],
    /// `s[i]` has nothing more to read.
    eof: [bool; 2],
    /// `s[i]`'s write side is shut down.
    shut: [bool; 2],
    /// While `s[1]` is connecting: the addresses still to try if it fails.
    connecting: Option<Vec<SocketAddr>>,
    /// When that connect started.
    since: Instant,
    /// We are the balancer: `s[1]` is connected once `READY` came.
    awaits: bool,
    /// The client is the balancer: send it `READY` once `s[1]` is connected.
    tells: bool,
    /// What each socket is registered for in epoll (empty: not registered).
    ev: [EpollFlags; 2],
}

impl Conn {
    fn can_redial(&self) -> bool {
        self.connecting.as_ref().is_some_and(|rest| !rest.is_empty())
    }
}

/// Accept on every listener and forward each connection where its `Dial` says. Runs until an epoll error.
pub fn forward(listeners: Vec<(TcpListener, Dial)>) -> io::Result<()> {
    run(listeners, false)
}

/// The same when every address is another `forward`'s on this machine: one whose app refuses counts as refusing.
pub fn balance(listeners: Vec<(TcpListener, Dial)>) -> io::Result<()> {
    run(listeners, true)
}

fn run(listeners: Vec<(TcpListener, Dial)>, awaits: bool) -> io::Result<()> {
    for (l, _) in &listeners {
        l.set_nonblocking(true)?;
    }
    let loops = std::thread::available_parallelism().map_or(1, |n| n.get()).min(LOOPS);
    for _ in 1..loops {
        let copy = listeners.iter().map(|(l, d)| Ok((l.try_clone()?, d.clone()))).collect::<io::Result<Vec<_>>>()?;
        std::thread::spawn(move || {
            if let Err(e) = event_loop(copy, awaits) {
                eprintln!("forge: forwarder: {e}");
            }
        });
    }
    event_loop(listeners, awaits)
}

fn listen_event(i: usize) -> EpollEvent {
    EpollEvent::new(EpollFlags::EPOLLIN | EpollFlags::EPOLLEXCLUSIVE, LISTENER | i as u64)
}

fn event_loop(listeners: Vec<(TcpListener, Dial)>, awaits: bool) -> io::Result<()> {
    let ep = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
    let (mut ls, mut dials) = (vec![], vec![]);
    for (i, (l, d)) in listeners.into_iter().enumerate() {
        ep.add(&l, listen_event(i))?;
        ls.push(l);
        dials.push(d);
    }
    let mut conns: Vec<Option<Conn>> = vec![];
    let mut free: Vec<usize> = vec![];
    let mut buf = vec![0u8; 64 << 10];
    let mut events = vec![EpollEvent::empty(); 256];
    let mut paused: Option<Instant> = None;
    // Connects that have another address to go on to, oldest first: when they started, and their slot.
    let mut dialing: VecDeque<(Instant, usize)> = VecDeque::new();
    loop {
        if paused.is_some_and(|t| t.elapsed() >= PAUSE) {
            paused = None;
            for (i, l) in ls.iter().enumerate() {
                ep.add(l, listen_event(i))?;
            }
        }
        let mut wait = if paused.is_some() { EpollTimeout::from(PAUSE.as_millis() as u16) } else { EpollTimeout::NONE };
        while let Some(&(since, id)) = dialing.front() {
            let c = conns[id].as_mut().filter(|c| c.since == since && c.connecting.is_some());
            let left = CONNECT.saturating_sub(since.elapsed());
            if c.is_some() && !left.is_zero() {
                if paused.is_none() {
                    wait = EpollTimeout::from(left.as_millis() as u16 + 1);
                }
                break;
            }
            dialing.pop_front();
            let Some(c) = c else { continue }; // connected or closed since
            if redial(c).is_err() || sync(&ep, id, c).is_err() {
                conns[id] = None;
                free.push(id);
            } else if c.can_redial() {
                dialing.push_back((c.since, id));
            }
        }
        let n = match ep.wait(&mut events, wait) {
            Ok(n) => n,
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        };
        for ev in &events[..n] {
            let tok = ev.data();
            if tok & LISTENER != 0 {
                let i = (tok & !LISTENER) as usize;
                loop {
                    let (s, from) = match ls[i].accept() {
                        Ok(c) => c,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) if matches!(e.kind(), ErrorKind::ConnectionAborted | ErrorKind::Interrupted) => continue,
                        Err(e) => {
                            complain("cannot accept a connection", &e);
                            // Not waited for, or the connection that is still there would wake us at once, again and again.
                            for l in &ls {
                                let _ = ep.delete(l);
                            }
                            paused = Some(Instant::now());
                            break;
                        }
                    };
                    let mut addrs = dials[i]();
                    let up = match dial(&mut addrs, awaits) {
                        Ok(up) => up,
                        Err(e) => {
                            complain("dropped a connection", &e);
                            continue;
                        }
                    };
                    keep_alive(&s);
                    let _ = (s.set_nonblocking(true), s.set_nodelay(true));
                    let c = Conn {
                        s: [s, up],
                        pending: [vec![], vec![]],
                        eof: [false; 2],
                        shut: [false; 2],
                        connecting: Some(addrs),
                        since: Instant::now(),
                        awaits,
                        tells: from.ip() == BALANCER,
                        ev: [EpollFlags::empty(); 2],
                    };
                    let id = free.pop().unwrap_or_else(|| {
                        conns.push(None);
                        conns.len() - 1
                    });
                    if c.can_redial() {
                        dialing.push_back((c.since, id));
                    }
                    conns[id] = Some(c);
                    if sync(&ep, id, conns[id].as_mut().unwrap()).is_err() {
                        conns[id] = None;
                        free.push(id);
                    }
                }
                continue;
            }
            let id = (tok >> 1) as usize;
            // Closed by an earlier event of this batch (or reused: a spurious wakeup is harmless).
            let Some(c) = conns.get_mut(id).and_then(Option::as_mut) else { continue };
            let since = c.since;
            let done = step(c, &mut buf).is_err();
            if c.since != since && c.can_redial() {
                dialing.push_back((c.since, id));
            }
            if done || sync(&ep, id, c).is_err() {
                conns[id] = None; // dropping the sockets closes them and takes them out of epoll
                free.push(id);
            }
        }
    }
}

/// How long a UDP client may be quiet before its socket towards the app goes; its next datagram gets a new one.
const UDP_IDLE: Duration = Duration::from_secs(60);
/// UDP clients at once per `forward_udp`; a datagram from one more is dropped.
const UDP_CLIENTS: usize = 4096;

/// (published socket, client), the client's own socket towards the app, and when it was last used.
type UdpClient = ((usize, SocketAddr), UdpSocket, Instant);

/// UDP for published ports, in one thread: each client gets a socket of its own towards the first address its `Dial`
/// gives, so that the app's answers find their way back to it. A client whose app refused (the port is closed, or its
/// replica gone) gets a new one with its next datagram, from the `Dial` again. Runs until an epoll error.
pub fn forward_udp(socks: Vec<(UdpSocket, Dial)>) -> io::Result<()> {
    let open = |dial: Dial| -> UdpDial {
        Arc::new(move || {
            let to = dial().into_iter().next().ok_or(ErrorKind::NotFound)?;
            let any: SocketAddr = if to.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (std::net::Ipv6Addr::UNSPECIFIED, 0).into() };
            let s = UdpSocket::bind(any)?;
            s.connect(to)?;
            Ok(s)
        })
    };
    forward_udp_with(socks.into_iter().map(|(s, d)| (s, open(d))).collect())
}

/// The same, with each new client's socket from its `UdpDial`.
pub fn forward_udp_with(socks: Vec<(UdpSocket, UdpDial)>) -> io::Result<()> {
    let ep = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
    for (i, (s, _)) in socks.iter().enumerate() {
        s.set_nonblocking(true)?;
        ep.add(s, EpollEvent::new(EpollFlags::EPOLLIN, LISTENER | i as u64))?;
    }
    // (published socket, client) -> slot in `out`.
    let mut clients: HashMap<(usize, SocketAddr), usize> = HashMap::new();
    let mut out: Vec<Option<UdpClient>> = vec![];
    let mut free: Vec<usize> = vec![];
    let mut buf = vec![0u8; 64 << 10];
    let mut events = vec![EpollEvent::empty(); 256];
    let mut swept = Instant::now();
    loop {
        let n = match ep.wait(&mut events, EpollTimeout::from(1000u16)) {
            Ok(n) => n,
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        };
        for ev in &events[..n] {
            let tok = ev.data();
            if tok & LISTENER != 0 {
                let i = (tok & !LISTENER) as usize;
                while let Ok((len, from)) = socks[i].0.recv_from(&mut buf) {
                    let id = match clients.get(&(i, from)) {
                        Some(id) => *id,
                        None if clients.len() >= UDP_CLIENTS => continue,
                        None => {
                            let Ok(s) = socks[i].1().and_then(|s| s.set_nonblocking(true).map(|_| s)) else { continue };
                            let id = free.pop().unwrap_or_else(|| {
                                out.push(None);
                                out.len() - 1
                            });
                            if ep.add(&s, EpollEvent::new(EpollFlags::EPOLLIN, id as u64)).is_err() {
                                free.push(id);
                                continue;
                            }
                            clients.insert((i, from), id);
                            out[id] = Some(((i, from), s, Instant::now()));
                            id
                        }
                    };
                    let (_, s, used) = out[id].as_mut().unwrap();
                    *used = Instant::now();
                    // Refused: an earlier datagram found the port closed. This one is lost, as UDP may lose it.
                    if s.send(&buf[..len]).is_err() {
                        clients.remove(&(i, from));
                        out[id] = None;
                        free.push(id);
                    }
                }
                continue;
            }
            let id = tok as usize;
            // Closed by an earlier event of this batch.
            let Some(((i, client), s, used)) = out.get_mut(id).and_then(Option::as_mut) else { continue };
            let gone = loop {
                match s.recv(&mut buf) {
                    Ok(len) => {
                        *used = Instant::now();
                        let _ = socks[*i].0.send_to(&buf[..len], *client);
                    }
                    Err(e) => break e.kind() != ErrorKind::WouldBlock,
                }
            };
            if gone {
                clients.remove(&(*i, *client));
                out[id] = None; // dropping the socket closes it and takes it out of epoll
                free.push(id);
            }
        }
        if swept.elapsed() >= Duration::from_secs(1) {
            swept = Instant::now();
            for (id, slot) in out.iter_mut().enumerate() {
                if let Some((key, _, used)) = slot
                    && used.elapsed() >= UDP_IDLE
                {
                    clients.remove(key);
                    *slot = None;
                    free.push(id);
                }
            }
        }
    }
}

/// Start a nonblocking connect to the first address that doesn't fail at once; the rest stay in `addrs`.
fn dial(addrs: &mut Vec<SocketAddr>, as_balancer: bool) -> io::Result<TcpStream> {
    let mut last = io::Error::other("no replica takes connections now");
    while !addrs.is_empty() {
        let a = addrs.remove(0);
        let fam = if a.is_ipv4() { AddressFamily::Inet } else { AddressFamily::Inet6 };
        let fd = match socket(fam, SockType::Stream, SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC, None) {
            Ok(fd) => fd,
            Err(e) => {
                last = e.into();
                continue;
            }
        };
        keep_alive(&fd);
        if as_balancer {
            let _ = setsockopt(&fd, sockopt::IpBindAddressNoPort, &true); // else each port serves one connection, not one per replica
            if let Err(e) = bind(fd.as_raw_fd(), &SockaddrStorage::from(SocketAddrV4::new(BALANCER, 0))) {
                last = e.into();
                continue;
            }
        }
        match connect(fd.as_raw_fd(), &SockaddrStorage::from(a)) {
            Ok(()) | Err(Errno::EINPROGRESS) => return Ok(TcpStream::from(fd)),
            Err(e) => last = e.into(),
        }
    }
    Err(last)
}

/// Give up on the address `c` is connecting to and go on to the next. The client's data is still unread.
fn redial(c: &mut Conn) -> io::Result<()> {
    let Some(rest) = &mut c.connecting else { return Ok(()) };
    c.s[1] = dial(rest, c.awaits).inspect_err(|e| complain("dropped a connection", e))?;
    c.ev[1] = EpollFlags::empty(); // the old socket left epoll when it closed
    c.since = Instant::now();
    Ok(())
}

/// Finish a pending connect (or move on to the next address), then move what bytes can move.
/// Err: the connection is finished or broken.
fn step(c: &mut Conn, buf: &mut [u8]) -> io::Result<()> {
    if let Some(rest) = &mut c.connecting {
        let connected = match c.s[1].take_error() {
            Ok(None) if c.awaits => match (&c.s[1]).read(&mut [0]) {
                Ok(1) => Ok(true),
                Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
                _ => Err(ErrorKind::ConnectionRefused.into()), // closed without `READY`
            },
            Ok(None) => Ok(c.s[1].peer_addr().is_ok()),
            Ok(Some(e)) | Err(e) => Err(e),
        };
        match connected {
            Ok(true) => {
                c.connecting = None;
                let _ = c.s[1].set_nodelay(true);
                if c.tells {
                    (&c.s[0]).write_all(&[READY])?;
                }
            }
            Ok(false) => return Ok(()), // still connecting
            Err(e) if rest.is_empty() => {
                complain("dropped a connection", &e);
                return Err(e);
            }
            _ => return redial(c),
        }
    }
    for i in 0..2 {
        let o = 1 - i;
        for _ in 0..ROUNDS {
            if !c.pending[i].is_empty() {
                match (&c.s[o]).write(&c.pending[i]) {
                    Ok(w) => drop(c.pending[i].drain(..w)),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
                if !c.pending[i].is_empty() {
                    continue;
                }
                c.pending[i] = Vec::new(); // an idle connection holds no buffer
            }
            if c.eof[i] {
                break;
            }
            let n = match (&c.s[i]).read(buf) {
                Ok(0) => {
                    c.eof[i] = true;
                    break;
                }
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            };
            let w = match (&c.s[o]).write(&buf[..n]) {
                Ok(w) => w,
                Err(e) if e.kind() == ErrorKind::WouldBlock => 0,
                Err(e) => return Err(e),
            };
            if w < n {
                c.pending[i] = buf[w..n].to_vec();
            }
        }
        // Pass a half-close on once everything before it is through.
        if c.eof[i] && c.pending[i].is_empty() && !c.shut[o] {
            c.shut[o] = true;
            let _ = c.s[o].shutdown(Shutdown::Write);
        }
    }
    if c.shut == [true; 2] { Err(ErrorKind::NotConnected.into()) } else { Ok(()) }
}

/// Register each socket for what it waits on now. A socket that waits on nothing is taken out of
/// epoll, or a hung-up peer would wake us forever.
fn sync(ep: &Epoll, id: usize, c: &mut Conn) -> io::Result<()> {
    for i in 0..2 {
        let mut want = EpollFlags::empty();
        if c.connecting.is_some() {
            if i == 1 {
                want = if c.awaits { EpollFlags::EPOLLIN } else { EpollFlags::EPOLLOUT }; // a failure wakes us either way
            }
        } else {
            if !c.eof[i] && c.pending[i].is_empty() {
                want |= EpollFlags::EPOLLIN;
            }
            if !c.pending[1 - i].is_empty() {
                want |= EpollFlags::EPOLLOUT;
            }
        }
        if want == c.ev[i] {
            continue;
        }
        let mut ev = EpollEvent::new(want, (id as u64) << 1 | i as u64);
        if want.is_empty() {
            ep.delete(&c.s[i])?;
        } else if c.ev[i].is_empty() {
            ep.add(&c.s[i], ev)?;
        } else {
            ep.modify(&c.s[i], &mut ev)?;
        }
        c.ev[i] = want;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    /// A backend that reads to EOF, then sends it all back and closes.
    fn backend() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                thread::spawn(move || {
                    let mut v = vec![];
                    s.read_to_end(&mut v).unwrap();
                    s.write_all(&v).unwrap();
                });
            }
        });
        a
    }

    fn forwarder(to: Vec<SocketAddr>) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        thread::spawn(move || forward(vec![(l, Arc::new(move || to.clone()))]));
        a
    }

    /// Each UDP client gets its own answers, through a socket of its own; one whose app went away is sent to the next.
    #[test]
    fn forwards_udp() {
        let echo = || {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            let a = s.local_addr().unwrap();
            thread::spawn(move || {
                let mut buf = [0u8; 100];
                while let Ok((n, from)) = s.recv_from(&mut buf) {
                    s.send_to(&[&buf[..n], from.port().to_string().as_bytes()].concat(), from).unwrap();
                }
            });
            a
        };
        let dead = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap(); // closed again at once
        let backends = Arc::new(Mutex::new(vec![dead, echo()]));
        let pub_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let via = pub_sock.local_addr().unwrap();
        let to = backends.clone();
        thread::spawn(move || forward_udp(vec![(pub_sock, Arc::new(move || to.lock().unwrap().clone()))]));
        let ask = |c: &UdpSocket, what: &[u8]| {
            c.send_to(what, via).unwrap();
            let mut buf = [0u8; 100];
            c.recv(&mut buf).map(|n| String::from_utf8_lossy(&buf[..n]).into_owned())
        };
        let client = || {
            let c = UdpSocket::bind("127.0.0.1:0").unwrap();
            c.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            c
        };
        let (a, b) = (client(), client());
        assert!(ask(&a, b"a").is_err()); // to the dead one: refused
        backends.lock().unwrap().remove(0);
        let (ra, rb) = (ask(&a, b"a").unwrap(), ask(&b, b"b").unwrap());
        assert!(ra.starts_with('a') && rb.starts_with('b'));
        assert_ne!(ra[1..], rb[1..], "both clients came from one port");
        assert_eq!(ask(&a, b"a").unwrap(), ra, "a client keeps its port");
    }

    fn round_trip(via: SocketAddr, data: &[u8]) -> Vec<u8> {
        let mut s = TcpStream::connect(via).unwrap();
        let writer = {
            let (mut s, data) = (s.try_clone().unwrap(), data.to_vec());
            thread::spawn(move || {
                s.write_all(&data).unwrap();
                s.shutdown(Shutdown::Write).unwrap(); // the half-close must reach the backend
            })
        };
        let mut back = vec![];
        s.read_to_end(&mut back).unwrap();
        writer.join().unwrap();
        back
    }

    #[test]
    fn forwards_both_ways_with_backpressure_and_half_close() {
        let via = forwarder(vec![backend()]);
        // Far more than the socket buffers hold, so both directions park bytes in `pending`.
        let data: Vec<u8> = (0..8 << 20).map(|i: u32| (i * 7 % 251) as u8).collect();
        assert!(round_trip(via, &data) == data);
    }

    #[test]
    fn many_connections_at_once() {
        let via = forwarder(vec![backend()]);
        let clients: Vec<_> = (0..64u8).map(|i| thread::spawn(move || round_trip(via, &[i; 1000]) == [i; 1000])).collect();
        assert!(clients.into_iter().all(|t| t.join().unwrap()));
    }

    #[test]
    fn skips_an_address_that_refuses() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap(); // closed again at once
        let via = forwarder(vec![dead, backend()]);
        assert_eq!(round_trip(via, b"hello"), b"hello");
    }

    #[test]
    fn balances_past_a_replica_whose_app_refuses() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let (broken, fine) = (forwarder(vec![dead]), forwarder(vec![backend()]));
        let balancer = |to: Vec<SocketAddr>| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let a = l.local_addr().unwrap();
            thread::spawn(move || balance(vec![(l, Arc::new(move || to.clone()))]));
            a
        };
        let via = balancer(vec![broken, fine]);
        for _ in 0..50 {
            assert_eq!(round_trip(via, b"hello"), b"hello");
        }
        assert_eq!(round_trip(fine, b"hello"), b"hello", "others see nothing of it");
        let mut v = vec![];
        let n = TcpStream::connect(balancer(vec![broken])).unwrap().read_to_end(&mut v);
        assert!(n.map_or(true, |n| n == 0));
    }

    #[test]
    fn goes_on_after_an_address_that_never_answers() {
        // A listener with a full queue ignores further connects, like a machine that is off.
        let off = TcpListener::bind("127.0.0.1:0").unwrap();
        unsafe { libc::listen(off.as_raw_fd(), 0) };
        let a = off.local_addr().unwrap();
        let fill: Vec<_> = (0..3).map(|_| TcpStream::connect_timeout(&a, Duration::from_millis(100))).collect();
        assert!(fill[2].is_err());

        let good = backend();
        let via = forwarder(vec![a, a, good]);
        let start = Instant::now();
        let clients: Vec<_> = (0..20u8).map(|i| thread::spawn(move || round_trip(via, &[i; 100]) == [i; 100])).collect();
        assert!(clients.into_iter().all(|t| t.join().unwrap()));
        assert!((CONNECT * 2..CONNECT * 3).contains(&start.elapsed()), "{:?}", start.elapsed());

        // The last address has no such limit.
        let via = forwarder(vec![a]);
        let client = thread::spawn(move || round_trip(via, b"patient"));
        thread::sleep(CONNECT + Duration::from_millis(500));
        thread::spawn(move || off.incoming().flatten().for_each(|mut s| drop(io::copy(&mut s.try_clone().unwrap(), &mut s))));
        drop(fill);
        assert_eq!(client.join().unwrap(), b"patient");
    }

    #[test]
    fn closes_the_client_when_nothing_accepts() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let via = forwarder(vec![dead]);
        let mut s = TcpStream::connect(via).unwrap();
        let mut v = vec![];
        assert!(s.read_to_end(&mut v).map_or(true, |n| n == 0));
    }

    /// Needs its own process: the limit and the open files are the whole process's.
    #[test]
    fn lives_with_few_descriptors() {
        use std::os::unix::process::CommandExt;
        if std::env::var_os("FORGE_TEST_FEW_FILES").is_none() {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args(["--exact", "fwd::tests::lives_with_few_descriptors", "--nocapture"]).env("FORGE_TEST_FEW_FILES", "1");
            unsafe { c.pre_exec(|| Errno::result(libc::setrlimit(libc::RLIMIT_NOFILE, &libc::rlimit { rlim_cur: 64, rlim_max: 512 })).map(drop).map_err(Into::into)) };
            let out = c.output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{err}");
            assert_eq!(err.matches("cannot accept a connection").count(), 1, "{err}");
            return;
        }
        let limit = || {
            let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) };
            l.rlim_cur
        };
        raise_nofile();
        raise_nofile(); // a second time must not forget the first limit
        assert_eq!(limit(), 512);
        let via = forwarder(vec![backend()]);
        let open: Vec<_> = (0..50).map(|_| TcpStream::connect(via).unwrap()).collect();
        assert_eq!(round_trip(via, b"more than 64"), b"more than 64");
        drop(open);

        let late = TcpStream::connect(via);
        let mut hog = vec![];
        while let Ok(f) = std::fs::File::open("/dev/null") {
            hog.push(f);
        }
        hog.pop();
        let client = TcpStream::connect(via).unwrap(); // takes the last descriptor, so it can't be accepted
        let cpu = || {
            let mut u: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
            Duration::new(u.ru_utime.tv_sec as u64 + u.ru_stime.tv_sec as u64, 0) + Duration::from_micros((u.ru_utime.tv_usec + u.ru_stime.tv_usec) as u64)
        };
        let before = cpu();
        thread::sleep(Duration::from_secs(1));
        let used = cpu() - before;
        assert!(used < Duration::from_millis(300), "spins: {used:?} of a second");
        drop((hog, late));
        let mut client = client;
        client.write_all(b"waited").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut back = vec![];
        client.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"waited", "taken from the queue once there is room");

        restore_nofile();
        assert_eq!(limit(), 64);
    }
}
