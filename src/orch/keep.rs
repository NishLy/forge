//! `forge up -d` runs the controller under a keeper, which does too little to fail. It holds the sockets that must
//! outlive a controller and starts a new one when it dies; that one takes over the running replicas. Meanwhile new
//! connections wait in the sockets' queues.

use super::up::{STOP, on_stop};
use super::{detach, lock, own_project, plan, read_state, state_dir, stop_left};
use anyhow::{Context, Result};
use nix::sys::signal::{SigHandler, Signal, kill, signal};
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};
use nix::unistd::Pid;
use std::collections::HashMap;
use std::fs;
use std::io::{IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

/// Tells the controller its socket to the keeper and the sockets kept for it: `FD NAME=FD ...`.
const ENV: &str = "FORGE_KEPT";

/// `forge up --keep`.
pub fn keep(file: &Path) -> Result<()> {
    let file = std::path::absolute(file)?;
    let (dir, project) = own_project(&file)?;
    // Each controller gets it too, so it stays locked if only one of us dies.
    let lock = lock(&dir, &project)?;
    fs::create_dir_all(state_dir(&project))?;
    let log = fs::OpenOptions::new().create(true).append(true).open(detach::log_path(&file)?)?;
    for fd in [1, 2] {
        nix::errno::Errno::result(unsafe { libc::dup2(log.as_raw_fd(), fd) })?;
    }
    for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        unsafe { signal(sig, SigHandler::Handler(on_stop)) }?;
    }
    let mut kept = HashMap::from([("lock".to_string(), OwnedFd::from(lock))]);
    let (mut was_up, mut fails) = (false, 0);
    loop {
        let (ours, theirs) = UnixDatagram::pair()?;
        ours.set_read_timeout(Some(Duration::from_millis(200)))?;
        let pass: Vec<RawFd> = kept.values().map(|f| f.as_raw_fd()).chain([theirs.as_raw_fd()]).collect();
        let names = kept.iter().map(|(n, f)| format!(" {n}={}", f.as_raw_fd())).collect::<String>();
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("up").arg("--file").arg(&file).env(ENV, format!("{}{names}", theirs.as_raw_fd()));
        unsafe {
            cmd.pre_exec(move || {
                for fd in &pass {
                    nix::errno::Errno::result(libc::fcntl(*fd, libc::F_SETFD, 0))?;
                }
                Ok(())
            })
        };
        let started = Instant::now();
        let mut child = cmd.spawn().context("start the controller")?;
        drop(theirs);
        let mut told = false;
        let status = loop {
            let status = child.try_wait()?;
            while let Some((name, fd)) = receive(&ours) {
                match fd {
                    Some(fd) => drop(kept.insert(name, fd)),
                    None => was_up = true,
                }
            }
            if let Some(s) = status {
                break s;
            }
            if STOP.load(Ordering::Relaxed) && !told {
                let _ = kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM);
                told = true;
            }
        };
        if status.success() {
            return Ok(());
        }
        if !was_up {
            std::process::exit(status.code().unwrap_or(1)); // it has said why
        }
        fails = if started.elapsed() > plan::STABLE { 1 } else { fails + 1 };
        let wait = if fails == 1 { Duration::ZERO } else { plan::backoff(fails - 1) };
        if !STOP.load(Ordering::Relaxed) {
            println!("forge: the controller of project {project} ended ({status}); starting a new one in {wait:?}");
        }
        let until = Instant::now() + wait;
        while Instant::now() < until && !STOP.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        if STOP.load(Ordering::Relaxed) {
            if let Some(st) = read_state(&project) {
                stop_left(&st);
                let _ = fs::remove_file(state_dir(&project).join("state.json"));
            }
            return Ok(());
        }
    }
}

/// A name and a socket to keep, or `None` with the news that the project is up.
fn receive(sock: &UnixDatagram) -> Option<(String, Option<OwnedFd>)> {
    let mut buf = [0u8; 256];
    let mut cmsg = nix::cmsg_space!([RawFd; 1]);
    let mut iov = [IoSliceMut::new(&mut buf)];
    let msg = recvmsg::<()>(sock.as_raw_fd(), &mut iov, Some(&mut cmsg), MsgFlags::MSG_CMSG_CLOEXEC).ok().filter(|m| m.bytes > 0)?;
    let fds = msg.cmsgs().ok()?.flat_map(|c| if let ControlMessageOwned::ScmRights(f) = c { f } else { vec![] }).map(|f| unsafe { OwnedFd::from_raw_fd(f) });
    let fd = fds.last();
    let n = msg.bytes;
    Some((String::from_utf8_lossy(&buf[..n]).into_owned(), fd))
}

/// The controller's side; without a keeper nothing is kept.
#[derive(Default)]
pub struct Kept {
    keeper: Option<UnixDatagram>,
    fds: HashMap<String, OwnedFd>,
}

impl Kept {
    /// Call it before any thread starts.
    pub fn take() -> Kept {
        let Ok(v) = std::env::var(ENV) else { return Kept::default() };
        unsafe { std::env::remove_var(ENV) };
        let own = |fd: &str| {
            let fd: RawFd = fd.parse().ok()?;
            // Replicas must not inherit it. It fails for a number that isn't open.
            nix::errno::Errno::result(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }).ok()?;
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        let mut words = v.split(' ');
        let keeper = words.next().and_then(own).map(|f| unsafe { UnixDatagram::from_raw_fd(f.into_raw_fd()) });
        Kept { keeper, fds: words.filter_map(|w| w.rsplit_once('=')).filter_map(|(n, fd)| Some((n.to_string(), own(fd)?))).collect() }
    }

    pub fn on(&self) -> bool {
        self.keeper.is_some()
    }

    pub fn get(&mut self, name: &str) -> Option<OwnedFd> {
        self.fds.remove(name)
    }

    /// `None` says that the project is up: from now on the controller is replaced if it dies.
    pub fn send(&self, name: &str, fd: Option<&dyn AsRawFd>) {
        let Some(k) = &self.keeper else { return };
        let fds: Vec<RawFd> = fd.map(|f| f.as_raw_fd()).into_iter().collect();
        let rights = [ControlMessage::ScmRights(&fds)];
        // It may have been killed; then nobody replaces us, but nothing else changes.
        let _ = sendmsg::<()>(k.as_raw_fd(), &[IoSlice::new(name.as_bytes())], if fds.is_empty() { &[] } else { &rights }, MsgFlags::MSG_NOSIGNAL, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn hands_sockets_over() {
        let (a, b) = UnixDatagram::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let k = Kept { keeper: Some(a), ..Kept::default() };
        k.send(&addr.to_string(), Some(&l));
        k.send("up", None);
        drop(l);
        let (name, fd) = receive(&b).unwrap();
        assert_eq!(TcpListener::from(fd.unwrap()).local_addr().unwrap(), name.parse().unwrap());
        assert!(matches!(receive(&b), Some((n, None)) if n == "up"));
        assert!(receive(&b).is_none());
    }
}
