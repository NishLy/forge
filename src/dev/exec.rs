//! `forge exec <svc> -- cmd`: join a running service's namespaces and run a command there.

use anyhow::{Context, Result, bail};
use nix::sched::{CloneFlags, setns};
use nix::sys::signal::{SigHandler, Signal, signal};
use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{ForkResult, chdir, chroot, execvp, fchdir, fork};
use std::ffi::CString;
use std::fs::{self, File};
use std::path::PathBuf;

/// Holds the pid of the service's `forge run` process, written by `forge dev`.
// shortcut: one pidfile per service name, so two `forge dev` sessions with the same service names clash; key by project dir when that happens.
pub fn pidfile(svc: &str) -> PathBuf {
    crate::image::data_dir().join("dev").join(format!("{svc}.pid"))
}

/// Host pid of the container's PID 1: the child of `forge run` that is pid 1 in its own namespace.
pub fn init_pid(run_pid: u32) -> Option<u32> {
    children(run_pid).into_iter().find(|c| status_field(*c, "NSpid:").is_some_and(|v| v.split_whitespace().last() == Some("1")))
}

fn children(pid: u32) -> Vec<u32> {
    let want = pid.to_string();
    let procs = fs::read_dir("/proc").into_iter().flatten().flatten();
    procs
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|p| status_field(*p, "PPid:").is_some_and(|v| v == want))
        .collect()
}

fn status_field(pid: u32, key: &str) -> Option<String> {
    let s = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    s.lines().find_map(|l| l.strip_prefix(key)).map(|v| v.trim().to_string())
}

/// Join the container's namespaces named in `ns` (`user` first, so we hold capabilities over the rest) and its root.
pub fn enter(init: u32, ns: &[&str]) -> Result<()> {
    // Open everything first: after joining the mount namespace, /proc is the container's.
    let fds: Vec<_> = ns.iter().map(|n| File::open(format!("/proc/{init}/ns/{n}")).with_context(|| format!("open namespace {n}"))).collect::<Result<_>>()?;
    let root = File::open(format!("/proc/{init}/root")).context("open container root")?;
    for (n, fd) in ns.iter().zip(fds) {
        setns(fd, CloneFlags::empty()).with_context(|| format!("setns {n}"))?;
    }
    // The mount namespace's root is not the pivoted rootfs; take init's root explicitly.
    fchdir(&root).context("fchdir root")?;
    chroot(".").context("chroot")?;
    Ok(chdir("/")?)
}

/// Run `cmd` in a service of `forge dev`, or in the container `run_pid` (a `forge run` process) holds.
pub fn exec(svc: &str, run_pid: Option<u32>, cmd: &[String]) -> Result<i32> {
    let run_pid = match run_pid {
        Some(p) => p,
        None => fs::read_to_string(pidfile(svc)).with_context(|| format!("{svc} is not running under `forge dev`"))?.trim().parse()?,
    };
    let init = init_pid(run_pid).with_context(|| format!("{svc}: container is not up (forge run pid {run_pid})"))?;
    // The app (init's child) has the image's environment; init itself still shows forge's.
    let env = children(init)
        .first()
        .and_then(|app| fs::read(format!("/proc/{app}/environ")).ok())
        .map(|b| b.split(|c| *c == 0).filter(|v| !v.is_empty()).map(|v| String::from_utf8_lossy(v).into_owned()).collect())
        .unwrap_or_else(|| vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()]);

    enter(init, &["user", "mnt", "pid", "uts", "ipc", "net"])?;

    let argv: Vec<CString> = cmd.iter().map(|a| CString::new(a.as_str())).collect::<Result<_, _>>()?;
    // setns(pid) only applies to children, so the command runs in a fork.
    match unsafe { fork() }.context("fork")? {
        ForkResult::Child => {
            let term = std::env::var_os("TERM"); // describes our terminal, not the one the app was started from
            // Single-threaded child: safe to replace the environment wholesale before exec.
            for (k, _) in std::env::vars_os() {
                unsafe { std::env::remove_var(k) };
            }
            for (k, v) in env.iter().filter_map(|kv| kv.split_once('=')) {
                unsafe { std::env::set_var(k, v) };
            }
            if let Some(t) = term {
                unsafe { std::env::set_var("TERM", t) };
            }
            let err = execvp(&argv[0], &argv).unwrap_err();
            eprintln!("forge: exec {}: {err}", cmd[0]);
            std::process::exit(127);
        }
        ForkResult::Parent { child } => {
            // Like system(): Ctrl-C is for the command, not for us.
            for sig in [Signal::SIGINT, Signal::SIGQUIT] {
                unsafe { signal(sig, SigHandler::SigIgn) }?;
            }
            loop {
                match waitpid(child, None) {
                    Ok(WaitStatus::Exited(_, code)) => return Ok(code),
                    Ok(WaitStatus::Signaled(_, sig, _)) => return Ok(128 + sig as i32),
                    Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
                    Err(e) => bail!("waitpid: {e}"),
                }
            }
        }
    }
}
