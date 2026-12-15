//! TCP forwarding for published ports (`fastcon run -p` and `up`'s load balancer): a few threads,
//! each an epoll loop over its share of the connections, instead of two threads per connection. The
//! listeners are in every loop's epoll with EPOLLEXCLUSIVE, so a new connection wakes one loop. Sockets are nonblocking; bytes
//! one side can't take yet wait in a buffer of that connection (allocated only while something
//! waits), and reading from the other side pauses until it drains.

use nix::errno::Errno;
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, SockaddrStorage, connect, socket};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::Arc;

/// Where a new connection goes: addresses to try in order; the first that accepts gets it.
pub type Dial = Arc<dyn Fn() -> Vec<SocketAddr> + Send + Sync>;

/// Event loops per `forward` call: enough to use a few cores, and idle ones only cost a stack.
const LOOPS: usize = 4;

/// Event tokens: listeners have this bit set; connections are `slot << 1 | side`.
const LISTENER: u64 = 1 << 63;
/// Reads per direction per wakeup, so one bulk transfer can't starve the other connections.
const ROUNDS: usize = 16;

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
    /// What each socket is registered for in epoll (empty: not registered).
    ev: [EpollFlags; 2],
}

/// Accept on every listener and forward each connection where its `Dial` says. Runs until an epoll error.
pub fn forward(listeners: Vec<(TcpListener, Dial)>) -> io::Result<()> {
    for (l, _) in &listeners {
        l.set_nonblocking(true)?;
    }
    let loops = std::thread::available_parallelism().map_or(1, |n| n.get()).min(LOOPS);
    for _ in 1..loops {
        let copy = listeners.iter().map(|(l, d)| Ok((l.try_clone()?, d.clone()))).collect::<io::Result<Vec<_>>>()?;
        std::thread::spawn(move || {
            if let Err(e) = event_loop(copy) {
                eprintln!("fastcon: forwarder: {e}");
            }
        });
    }
    event_loop(listeners)
}

fn event_loop(listeners: Vec<(TcpListener, Dial)>) -> io::Result<()> {
    let ep = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
    let (mut ls, mut dials) = (vec![], vec![]);
    for (i, (l, d)) in listeners.into_iter().enumerate() {
        ep.add(&l, EpollEvent::new(EpollFlags::EPOLLIN | EpollFlags::EPOLLEXCLUSIVE, LISTENER | i as u64))?;
        ls.push(l);
        dials.push(d);
    }
    let mut conns: Vec<Option<Conn>> = vec![];
    let mut free: Vec<usize> = vec![];
    let mut buf = vec![0u8; 64 << 10];
    let mut events = vec![EpollEvent::empty(); 256];
    loop {
        let n = match ep.wait(&mut events, EpollTimeout::NONE) {
            Ok(n) => n,
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        };
        for ev in &events[..n] {
            let tok = ev.data();
            if tok & LISTENER != 0 {
                let i = (tok & !LISTENER) as usize;
                // shortcut: an accept error other than EAGAIN (e.g. EMFILE) is retried on the next wakeup, which spins while it lasts.
                while let Ok((s, _)) = ls[i].accept() {
                    let mut addrs = dials[i]();
                    let Some(up) = dial(&mut addrs) else { continue };
                    let _ = (s.set_nonblocking(true), s.set_nodelay(true));
                    let c = Conn {
                        s: [s, up],
                        pending: [vec![], vec![]],
                        eof: [false; 2],
                        shut: [false; 2],
                        connecting: Some(addrs),
                        ev: [EpollFlags::empty(); 2],
                    };
                    let id = free.pop().unwrap_or_else(|| {
                        conns.push(None);
                        conns.len() - 1
                    });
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
            if step(c, &mut buf).is_err() || sync(&ep, id, c).is_err() {
                conns[id] = None; // dropping the sockets closes them and takes them out of epoll
                free.push(id);
            }
        }
    }
}

/// Start a nonblocking connect to the first address that doesn't fail at once; the rest stay in `addrs`.
fn dial(addrs: &mut Vec<SocketAddr>) -> Option<TcpStream> {
    while !addrs.is_empty() {
        let a = addrs.remove(0);
        let fam = if a.is_ipv4() { AddressFamily::Inet } else { AddressFamily::Inet6 };
        let Ok(fd) = socket(fam, SockType::Stream, SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC, None) else { continue };
        match connect(fd.as_raw_fd(), &SockaddrStorage::from(a)) {
            Ok(()) | Err(Errno::EINPROGRESS) => return Some(TcpStream::from(fd)),
            Err(_) => {}
        }
    }
    None
}

/// Finish a pending connect (or move on to the next address), then move what bytes can move.
/// Err: the connection is finished or broken.
fn step(c: &mut Conn, buf: &mut [u8]) -> io::Result<()> {
    if let Some(rest) = &mut c.connecting {
        match c.s[1].take_error() {
            Ok(None) if c.s[1].peer_addr().is_ok() => {
                c.connecting = None;
                let _ = c.s[1].set_nodelay(true);
            }
            Ok(None) => return Ok(()), // still connecting
            _ => {
                c.s[1] = dial(rest).ok_or(ErrorKind::ConnectionRefused)?;
                c.ev[1] = EpollFlags::empty(); // the old socket left epoll when it closed
                return Ok(());
            }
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
                want = EpollFlags::EPOLLOUT;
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
    fn closes_the_client_when_nothing_accepts() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let via = forwarder(vec![dead]);
        let mut s = TcpStream::connect(via).unwrap();
        let mut v = vec![];
        assert!(s.read_to_end(&mut v).map_or(true, |n| n == 0));
    }
}
