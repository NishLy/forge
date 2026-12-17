//! Health probes that run inside a replica's namespaces (joined with setns on its PID 1).

use nix::sched::{CloneFlags, setns};
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{ForkResult, execvpe, fork};
use std::os::fd::AsRawFd;
use std::ffi::CString;
use std::fs::File;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

pub enum Probe {
    /// `health.cmd`, run in the container: exit 0 = healthy.
    Cmd(Vec<String>),
    /// No health cmd: something accepts on this container port.
    Tcp(u16),
    /// Nothing to check: running is healthy.
    Running,
}

/// Host pid of the container's PID 1: the child of `forge run` that is pid 1 in its own namespace.
pub fn container_init(run_pid: u32) -> Option<i32> {
    let kids = std::fs::read_to_string(format!("/proc/{run_pid}/task/{run_pid}/children")).ok()?;
    kids.split_whitespace()
        .find(|k| {
            std::fs::read_to_string(format!("/proc/{k}/status"))
                .is_ok_and(|s| s.lines().any(|l| l.starts_with("NSpid:") && l.split_whitespace().last() == Some("1")))
        })?
        .parse()
        .ok()
}

pub fn probe(run_pid: u32, p: &Probe, timeout: Duration) -> bool {
    let Some(init) = container_init(run_pid) else { return matches!(p, Probe::Running) };
    match p {
        Probe::Running => true,
        Probe::Tcp(port) => {
            let addr = SocketAddr::from(([127, 0, 0, 1], *port));
            in_container(init, timeout, || TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok() as i32 ^ 1)
        }
        Probe::Cmd(cmd) => {
            // The controller is multithreaded, so the child sticks to system calls and malloc, which libc keeps usable after fork.
            let Ok(argv) = cmd.iter().map(|a| CString::new(a.as_str())).collect::<Result<Vec<_>, _>>() else { return false };
            let app = crate::dev::app_pid(init as u32);
            let Some(caps) = crate::caps::of(init as u32) else { return false };
            let Ok(null) = File::options().write(true).open("/dev/null") else { return false };
            if argv.is_empty() {
                return false;
            }
            crate::seccomp::prepare();
            in_container(init, timeout, || {
                let env = crate::dev::app_env(app); // before Landlock, which keeps us from reading the app's /proc/PID/environ
                if crate::seccomp::install().is_err() || crate::caps::bound(caps).is_err() || crate::linux::exec_only_inside().is_err() {
                    return 126;
                }
                unsafe { (libc::dup2(null.as_raw_fd(), 1), libc::dup2(null.as_raw_fd(), 2)) };
                if crate::linux::close_inherited().is_err() {
                    return 126;
                }
                crate::fwd::restore_nofile();
                // execvpe looks in our PATH, not in `env`'s.
                if let Some(path) = env.iter().find(|v| v.to_bytes().starts_with(b"PATH=")) {
                    unsafe { libc::putenv(path.as_ptr().cast_mut()) };
                }
                if crate::caps::keep(caps).is_err() {
                    return 126;
                }
                let _ = execvpe(&argv[0], &argv, &env);
                127
            })
        }
    }
}

/// Fork, join the container's user, mount, net, uts and ipc namespaces, run `f` and wait up to `timeout` for exit 0.
// shortcut: the probe isn't in the container's pid namespace (that needs a second fork); add it if a health cmd inspects processes.
fn in_container(init: i32, timeout: Duration, f: impl FnOnce() -> i32) -> bool {
    let Ok(ns) = ["user", "mnt", "net", "uts", "ipc"].iter().map(|n| File::open(format!("/proc/{init}/ns/{n}"))).collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    let child = match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            let code = if ns.iter().all(|n| setns(n, CloneFlags::empty()).is_ok()) { f() } else { 126 };
            unsafe { libc::_exit(code) }
        }
        Ok(ForkResult::Parent { child }) => child,
        Err(_) => return false,
    };
    let start = Instant::now();
    loop {
        match waitpid(child, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(50)),
            Ok(WaitStatus::StillAlive) => {
                let _ = kill(child, Signal::SIGKILL);
                let _ = waitpid(child, None);
                return false;
            }
            Ok(WaitStatus::Exited(_, code)) => return code == 0,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}
