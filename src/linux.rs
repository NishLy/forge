//! Rootless Linux backend: user + mount + pid + uts + ipc + net namespaces, pivot_root, exec.
//! No daemon: this process is the container's parent and lives exactly as long as it.

use crate::RunSpec;
use anyhow::{Context, Result, bail};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use nix::sys::signal::{SigHandler, Signal, signal};
use nix::sys::statvfs::{FsFlags, statvfs};
use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{ForkResult, Pid, chdir, execvp, fork, getgid, getuid, pivot_root, sethostname};
use std::ffi::CString;
use std::fs;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};

static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(sig: libc::c_int) {
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 {
        unsafe { libc::kill(pid, sig) };
    }
}

pub fn run(spec: &RunSpec) -> Result<i32> {
    // Bind published ports while still in the host network namespace; the sockets stay there.
    let (mut listeners, mut udp) = (vec![], vec![]);
    for (addr, ctr, is_udp) in &spec.ports {
        let what = || format!("publish {addr}{}", if *is_udp { "/udp" } else { "" });
        match is_udp {
            false => listeners.push((TcpListener::bind(addr).with_context(what)?, *ctr)),
            true => udp.push((std::net::UdpSocket::bind(addr).with_context(what)?, *ctr)),
        }
    }
    if let Some(s) = &spec.scratch {
        for d in ["upper", "work", "merged"] {
            fs::create_dir_all(s.join(d))?;
        }
    }

    let rest = CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID | CloneFlags::CLONE_NEWUTS | CloneFlags::CLONE_NEWIPC;
    match spec.net {
        Some((holder, addr)) => {
            join_net(holder, addr)?;
            unshare(rest).context("unshare")?;
        }
        None => {
            enter_userns(rest | CloneFlags::CLONE_NEWNET)?;
            // The kernel counts each user's processes per user namespace, so this one counts the container's alone.
            // shortcut: a container that joins a project network shares the holder's user namespace, so only a cgroup limits it.
            let limit = libc::rlimit { rlim_cur: spec.pids, rlim_max: spec.pids };
            nix::errno::Errno::result(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &limit) }).context("limit processes")?;
        }
    }

    // The first child of a process that unshared CLONE_NEWPID becomes PID 1 of the new namespace.
    let code = match unsafe { fork() }.context("fork")? {
        ForkResult::Child => {
            drop((listeners, udp)); // the container can take over this process, and these are the host's
            // Errors here can't propagate to the parent; print and exit like a failed exec.
            let err = child(spec).unwrap_err();
            eprintln!("forge: {err:#}");
            std::process::exit(127);
        }
        ForkResult::Parent { child } => {
            CHILD.store(child.as_raw(), Ordering::Relaxed);
            for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP, Signal::SIGQUIT] {
                unsafe { signal(sig, SigHandler::Handler(forward)) }?;
            }
            // After unshare(CLONE_NEWPID) this process can't create threads, so ports are forwarded
            // by a second child: it lands in the container's pid namespace and dies with it. Its root is the
            // host's, so it must not be dumpable: otherwise the container has our files in /proc/2/root.
            nix::sys::prctl::set_dumpable(false).context("hide the port forwarder")?;
            if !spec.ports.is_empty()
                && let ForkResult::Child = unsafe { fork() }.context("fork port forwarder")? {
                    for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP, Signal::SIGQUIT] {
                        unsafe { signal(sig, SigHandler::SigDfl) }?; // CHILD's pid means nothing in here
                    }
                    crate::fwd::raise_nofile(); // the container's command was forked before
                    // We live in the container's netns now: dial its loopback.
                    let local = |port: u16| std::sync::Arc::new(move || vec![std::net::SocketAddr::from(([127u8, 0, 0, 1], port))]) as crate::fwd::Dial;
                    let udp: Vec<_> = udp.into_iter().map(|(s, port)| (s, local(port))).collect();
                    let tcp: Vec<_> = listeners.into_iter().map(|(l, port)| (l, local(port))).collect();
                    let result = match (tcp.is_empty(), udp.is_empty()) {
                        (true, _) => crate::fwd::forward_udp(udp),
                        (false, true) => crate::fwd::forward(tcp),
                        (false, false) => {
                            std::thread::spawn(move || crate::fwd::forward_udp(udp).inspect_err(|e| eprintln!("forge: port forwarder: {e}")));
                            crate::fwd::forward(tcp)
                        }
                    };
                    if let Err(e) = result {
                        eprintln!("forge: port forwarder: {e}");
                    }
                    std::process::exit(0);
                }
            drop((listeners, udp));
            wait_for(child)
        }
    };
    // A SIGKILLed forge can't get here; the next `forge run`, `forge down` or `forge agent` sweeps its scratch dir.
    if let Some(s) = spec.scratch.as_ref().filter(|_| !spec.keep_scratch) {
        rm_rf(s);
    }
    code
}

/// unshare(CLONE_NEWUSER | extra) and become root in it. With a /etc/subuid + /etc/subgid range and the
/// setuid newuidmap/newgidmap helpers, container uids 1..N map to that range (so images can switch
/// users); otherwise only uid 0 exists. Returns whether the full range is mapped.
pub fn enter_userns(extra: CloneFlags) -> Result<bool> {
    let (uid, gid) = (getuid(), getgid());
    let user = nix::unistd::User::from_uid(uid).ok().flatten().map(|u| u.name).unwrap_or_default();
    let ranges = subid_ranges();
    let flags = CloneFlags::CLONE_NEWUSER | extra;

    let Some(((su, sn), (sg, gn))) = ranges else {
        unshare(flags).map_err(|e| anyhow::anyhow!("unshare: {e}{}", userns_hint()))?;
        fs::write("/proc/self/uid_map", format!("0 {uid} 1"))
            .map_err(|e| anyhow::anyhow!("uid_map: {e}{}", userns_hint()))?;
        fs::write("/proc/self/setgroups", "deny").context("setgroups")?;
        fs::write("/proc/self/gid_map", format!("0 {gid} 1")).context("gid_map")?;
        check_capabilities()?;
        return Ok(false);
    };

    // Only a process outside the new namespace may write our maps, so a helper forked first
    // waits for the unshare, then runs newuidmap/newgidmap on our pid.
    let me = nix::unistd::getpid().to_string();
    let (mut go_r, mut go_w) = io::pipe()?;
    let helper = match unsafe { fork() }.context("fork id-map helper")? {
        ForkResult::Child => {
            drop(go_w);
            let mut b = [0u8];
            let ok = io::Read::read(&mut go_r, &mut b).is_ok_and(|n| n == 1)
                && [("newuidmap", uid.as_raw(), su, sn), ("newgidmap", gid.as_raw(), sg, gn)].iter().all(|(bin, id, start, n)| {
                    std::process::Command::new(bin)
                        .args([me.as_str(), "0", &id.to_string(), "1", "1", &start.to_string(), &n.to_string()])
                        .status()
                        .is_ok_and(|s| s.success())
                });
            std::process::exit(if ok { 0 } else { 1 });
        }
        ForkResult::Parent { child } => child,
    };
    drop(go_r);
    let unshared = unshare(flags);
    let _ = io::Write::write_all(&mut go_w, if unshared.is_ok() { b"1" } else { b"" });
    drop(go_w);
    let mapped = matches!(waitpid(helper, None), Ok(WaitStatus::Exited(_, 0)));
    unshared.map_err(|e| anyhow::anyhow!("unshare: {e}{}", userns_hint()))?;
    if !mapped {
        bail!("newuidmap/newgidmap failed for {user} (ranges {su}+{sn}, {sg}+{gn}){}", userns_hint());
    }
    check_capabilities()?;
    Ok(true)
}

/// Ubuntu's AppArmor lets the unshare succeed and then denies every capability in the new namespace,
/// which would fail later as a puzzling "Operation not permitted" on some chown or mount.
fn check_capabilities() -> Result<()> {
    let profile = fs::read_to_string("/proc/self/attr/current").unwrap_or_default();
    if profile.starts_with("unprivileged_userns") {
        bail!("AppArmor does not let forge act as root in its user namespace{}", userns_hint());
    }
    Ok(())
}

/// Our (start, count) ranges in /etc/subuid and /etc/subgid, if both exist.
pub fn subid_ranges() -> Option<((u32, u32), (u32, u32))> {
    let user = nix::unistd::User::from_uid(getuid()).ok().flatten().map(|u| u.name).unwrap_or_default();
    subid_range("/etc/subuid", &user, getuid().as_raw()).zip(subid_range("/etc/subgid", &user, getgid().as_raw()))
}

/// First `name:start:count` line in /etc/subuid-style files for this user (by name or numeric id).
fn subid_range(file: &str, user: &str, id: u32) -> Option<(u32, u32)> {
    let text = fs::read_to_string(file).ok()?;
    parse_subid(&text, user, id)
}

fn parse_subid(text: &str, user: &str, id: u32) -> Option<(u32, u32)> {
    text.lines().find_map(|l| {
        let mut f = l.trim().split(':');
        let who = f.next()?;
        if who != user && who != id.to_string() {
            return None;
        }
        Some((f.next()?.parse().ok()?, f.next()?.parse::<u32>().ok().filter(|n| *n > 0)?))
    })
}

/// `forge unshare -- cmd`: run a host command as root of the user namespace, e.g. to delete
/// image or container files owned by subordinate uids.
pub fn unshare_exec(cmd: &[String]) -> Result<std::convert::Infallible> {
    enter_userns(CloneFlags::empty())?;
    let argv: Vec<CString> = cmd.iter().map(|a| CString::new(a.as_str())).collect::<Result<_, _>>()?;
    let err = execvp(&argv[0], &argv).unwrap_err();
    bail!("exec {}: {err}", cmd[0])
}

/// The holder's address on every container link: the containers' gateway, DNS server and egress relay.
pub const GATEWAY: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 88, 0, 1);
/// Port the holder's firewall redirects relayed outbound TCP to.
pub const RELAY_PORT: u16 = 15001;

/// `forge net`: own a user + network namespace that `run --net` containers link into, and wait to be
/// killed (our parent's death kills us too, unless `keep`: the next controller goes on with this one). Hands its parent (over stdout, a unix socket) the relay's
/// TCP listener and the DNS socket, both living in this namespace; the parent serves them from the host.
pub fn net_holder(keep: bool) -> Result<()> {
    use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
    use std::os::fd::AsRawFd;
    if !keep {
        nix::sys::prctl::set_pdeathsig(Signal::SIGKILL).context("pdeathsig")?;
    }
    enter_userns(CloneFlags::CLONE_NEWNET)?;
    loopback_up();
    // Containers' traffic is routed through us, to each other and (with pasta) to the internet.
    fs::write("/proc/sys/net/ipv4/ip_forward", "1").context("enable forwarding")?;
    let relay = TcpListener::bind(("0.0.0.0", RELAY_PORT)).context("bind relay")?;
    let dns = std::net::UdpSocket::bind("0.0.0.0:53").context("bind dns")?;
    let fds = [relay.as_raw_fd(), dns.as_raw_fd()];
    sendmsg::<()>(1, &[io::IoSlice::new(b"ready")], &[ControlMessage::ScmRights(&fds)], MsgFlags::empty(), None).context("hand over sockets")?;
    loop {
        nix::unistd::pause();
    }
}

/// Join the holder's user namespace (root there, like every container of the project), get our own
/// netns and link it to the holder's with a veth pair: a /32 each way, the holder as gateway, so every
/// packet passes the holder's firewall. Must run before CLONE_NEWPID: `ip` is our child.
/// Without an address, share the holder's netns itself, like the containers of a CRI pod.
fn join_net(holder: u32, addr: Option<std::net::Ipv4Addr>) -> Result<()> {
    use nix::sched::setns;
    let ns = |kind: &str| fs::File::open(format!("/proc/{holder}/ns/{kind}")).with_context(|| format!("network holder {holder} is gone"));
    let (user, net) = (ns("user")?, ns("net")?);
    setns(&user, CloneFlags::CLONE_NEWUSER).context("join the network's user namespace")?;
    let Some(addr) = addr else { return setns(&net, CloneFlags::CLONE_NEWNET).context("join the network namespace") };
    unshare(CloneFlags::CLONE_NEWNET).context("unshare net")?;
    // The holder's firewall knows each container by this name: `fc` + our pid.
    let peer = format!("fc{}", nix::unistd::getpid());
    let gw = GATEWAY.to_string();
    ip(&["link", "add", "eth0", "type", "veth", "peer", "name", &peer, "netns", &holder.to_string()], None)?;
    ip(&["addr", "add", &format!("{addr}/32"), "dev", "eth0"], None)?;
    ip(&["link", "set", "eth0", "up"], None)?;
    ip(&["route", "add", &gw, "dev", "eth0"], None)?;
    ip(&["route", "add", "default", "via", &gw], None)?;
    ip(&["addr", "add", &format!("{gw}/32"), "dev", &peer], Some(&net))?;
    ip(&["link", "set", &peer, "up"], Some(&net))?;
    ip(&["route", "add", &format!("{addr}/32"), "dev", &peer], Some(&net))?;
    Ok(())
}

/// Run iproute2's `ip`, optionally inside another network namespace.
// shortcut: shells out to `ip` instead of speaking rtnetlink; replace it if iproute2 can't be assumed.
fn ip(args: &[&str], netns: Option<&fs::File>) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("ip");
    cmd.args(args);
    if let Some(fd) = netns.map(|f| f.as_raw_fd()) {
        unsafe { cmd.pre_exec(move || if libc::setns(fd, libc::CLONE_NEWNET) == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }) };
    }
    let st = cmd.status().context("run `ip` (install iproute2)")?;
    if !st.success() {
        bail!("ip {}: {st}", args.join(" "));
    }
    Ok(())
}

/// Copy both ways until both sides are done, passing each half-close on.
pub fn splice(a: TcpStream, b: TcpStream) {
    let (Ok(mut a2), Ok(mut b2)) = (a.try_clone(), b.try_clone()) else { return };
    let up = std::thread::spawn(move || {
        let _ = io::copy(&mut a2, &mut b2);
        let _ = b2.shutdown(Shutdown::Write);
    });
    let (mut a, mut b) = (a, b);
    let _ = io::copy(&mut b, &mut a);
    let _ = a.shutdown(Shutdown::Write);
    let _ = up.join();
}

/// Reap every child, not just PID 1: the kernel won't finish tearing down the pid namespace while
/// the port forwarder (our child, living in it) is an unreaped zombie.
fn wait_for(child: Pid) -> Result<i32> {
    loop {
        match waitpid(None, None) {
            Ok(WaitStatus::Exited(pid, code)) if pid == child => return Ok(code),
            Ok(WaitStatus::Signaled(pid, sig, _)) if pid == child => return Ok(128 + sig as i32),
            Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
            Err(e) => bail!("waitpid: {e}"),
        }
    }
}

fn child(spec: &RunSpec) -> Result<std::convert::Infallible> {
    close_inherited()?;
    // Container dies with forge: killing PID 1 tears down the whole pid namespace.
    nix::sys::prctl::set_pdeathsig(Signal::SIGKILL).context("pdeathsig")?;
    for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP, Signal::SIGQUIT] {
        unsafe { signal(sig, SigHandler::SigDfl) }?;
    }

    // Own mount namespace, so pivot_root doesn't also move the parent's root (it cleans up via host paths).
    unshare(CloneFlags::CLONE_NEWNS).context("unshare mount ns")?;
    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_PRIVATE, None::<&str>)
        .map_err(|e| anyhow::anyhow!("make / private: {e}{}", userns_hint()))?;
    let root = match &spec.scratch {
        Some(s) => mount_overlay(&spec.root.display().to_string(), s)?,
        None => {
            mount(Some(&spec.root), &spec.root, None::<&str>, MsFlags::MS_BIND | MsFlags::MS_REC, None::<&str>)
                .context("bind rootfs")?;
            spec.root.clone()
        }
    };

    let proc_dir = ctr_path(&root, "/proc", true)?;
    mount(Some("proc"), &proc_dir, Some("proc"), MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC, None::<&str>)
        .context("mount /proc")?;
    // Real root is also root in the container, and these files ask for no more than that.
    if fs::read_to_string("/proc/self/uid_map")?.split_whitespace().take(2).eq(["0", "0"]) {
        for name in ["bus", "fs", "irq", "sys", "sysrq-trigger"] {
            let p = proc_dir.join(name);
            if p.exists() {
                mount_volume(&p, &p, true).with_context(|| format!("read-only /proc/{name}"))?;
            }
        }
    }

    // Best effort: the kernel refuses it where forge itself runs in a container, and few programs need it (mongod does).
    let _ = mount(Some("sysfs"), &ctr_path(&root, "/sys", true)?, Some("sysfs"), MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC, None::<&str>);
    mount_dev(&ctr_path(&root, "/dev", true)?)?;

    for v in &spec.volumes {
        let target = ctr_path(&root, &v.ctr, v.host.is_dir())?;
        mount_volume(&v.host, &target, v.ro).with_context(|| format!("volume {} -> {}", v.host.display(), v.ctr))?;
    }

    // pivot_root(".", ".") stacks the old root under the new one; detaching "." then drops it.
    chdir(root.as_path()).context("chdir rootfs")?;
    pivot_root(".", ".").context("pivot_root")?;
    umount2(".", MntFlags::MNT_DETACH).context("detach old root")?;
    chdir(spec.workdir.as_str()).with_context(|| format!("workdir {}", spec.workdir))?;

    sethostname(&spec.name).context("sethostname")?;
    loopback_up();
    crate::seccomp::install()?; // before the command exists: it could take over this process
    crate::caps::bound(spec.caps).context("limit capabilities")?;
    exec_only_inside()?;

    // Single-threaded child: safe to replace the environment wholesale before exec.
    wipe_env();
    for kv in &spec.env {
        if let Some((k, v)) = kv.split_once('=') {
            unsafe { std::env::set_var(k, v) };
        }
    }

    let argv: Vec<CString> = spec.cmd.iter().map(|a| CString::new(a.as_str())).collect::<Result<_, _>>()?;
    // We stay PID 1 as a tiny init: the kernel drops signals to a PID 1 without handlers (so
    // SIGTERM wouldn't stop `python`), and someone has to reap orphaned zombies.
    match unsafe { fork() }.context("fork command")? {
        ForkResult::Child => {
            if !spec.user.is_empty() {
                let (uid, gid) = resolve_user(&spec.user)?;
                // So the user can open /dev/stdout and the like. Only pipes: a file or terminal is the caller's to keep.
                for fd in [io::stdin().as_fd(), io::stdout().as_fd(), io::stderr().as_fd()] {
                    if nix::sys::stat::fstat(fd).is_ok_and(|s| s.st_mode & libc::S_IFMT == libc::S_IFIFO) {
                        let _ = nix::unistd::fchown(fd, Some(uid), None);
                    }
                }
                // Drop groups first; setgroups is denied (EPERM) when only uid 0 is mapped, and then there are none to drop.
                let _ = nix::unistd::setgroups(&[gid]);
                nix::unistd::setgid(gid).with_context(|| format!("user {}: setgid {gid}", spec.user))?;
                nix::unistd::setuid(uid).with_context(|| format!("user {}: setuid {uid} (needs a /etc/subuid range)", spec.user))?;
            }
            // Like docker: images rarely set HOME, and tools such as go and npm need it.
            if std::env::var_os("HOME").is_none() {
                let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
                unsafe { std::env::set_var("HOME", home(&passwd, getuid().as_raw())) };
            }
            crate::caps::keep(spec.caps).context("drop capabilities")?;
            let err = exec_cmd(&argv);
            bail!("exec {}: {err}", spec.cmd[0])
        }
        ForkResult::Parent { child } => {
            CHILD.store(child.as_raw(), Ordering::Relaxed);
            for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP, Signal::SIGQUIT] {
                unsafe { signal(sig, SigHandler::Handler(forward)) }?;
            }
            loop {
                match waitpid(None, None) {
                    Ok(WaitStatus::Exited(pid, code)) if pid == child => std::process::exit(code),
                    Ok(WaitStatus::Signaled(pid, sig, _)) if pid == child => std::process::exit(128 + sig as i32),
                    Err(nix::errno::Errno::ECHILD) => std::process::exit(127),
                    _ => {}
                }
            }
        }
    }
}

/// Zero our environment where the kernel shows it to the container, /proc/PID/environ: it is the user's, with their secrets.
/// Only this process's copy; the variables are gone for us too.
pub fn wipe_env() {
    unsafe extern "C" {
        static environ: *const *mut libc::c_char;
    }
    unsafe {
        let mut var = environ;
        while !var.is_null() && !(*var).is_null() {
            std::ptr::write_bytes(*var, 0, libc::strlen(*var));
            var = var.add(1);
        }
        // So nothing walks the emptied strings.
        libc::clearenv();
    }
}

/// Run the container's command, found in PATH like execvp does. glibc's execvp runs a file the kernel refuses (ENOEXEC)
/// with /bin/sh, so a binary for another CPU failed with ENOENT (no /bin/sh) or a shell syntax error; Docker and musl
/// refuse it.
pub fn exec_cmd(argv: &[CString]) -> anyhow::Error {
    let err = exec_in(argv, &std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into()));
    if err == nix::errno::Errno::ENOEXEC {
        return anyhow::anyhow!("{err}: not a program for this machine ({}), or a script without a #! line", std::env::consts::ARCH);
    }
    err.into()
}

fn exec_in(argv: &[CString], path: &std::ffi::OsStr) -> nix::errno::Errno {
    use nix::errno::Errno;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let name = argv[0].to_bytes();
    if name.is_empty() {
        return Errno::ENOENT;
    }
    if name.contains(&b'/') {
        return nix::unistd::execv(&argv[0], argv).unwrap_err();
    }
    let mut err = Errno::ENOENT;
    for dir in std::env::split_paths(path) {
        let Ok(file) = CString::new(dir.join(std::ffi::OsStr::from_bytes(name)).into_os_string().into_vec()) else { continue };
        match nix::unistd::execv(&file, argv).unwrap_err() {
            Errno::EACCES => err = Errno::EACCES, // like execvp: keep looking, and report it if nothing runs
            Errno::ENOENT | Errno::ENOTDIR => {}
            e => return e,
        }
    }
    err
}

/// A /dev of our own, with what programs expect there.
fn mount_dev(dev: &Path) -> Result<()> {
    let tmpfs = |at: &Path, flags, opts| mount(Some("tmpfs"), at, Some("tmpfs"), MsFlags::MS_NOSUID | flags, Some(opts)).with_context(|| format!("mount {}", at.display()));
    tmpfs(dev, MsFlags::empty(), "mode=755,size=65536k")?;
    // Rootless can't mknod; bind the host's device nodes instead.
    for name in ["null", "zero", "full", "random", "urandom", "tty"] {
        let target = dev.join(name);
        fs::File::create(&target)?;
        mount(Some(&Path::new("/dev").join(name)), &target, None::<&str>, MsFlags::MS_BIND, None::<&str>).with_context(|| format!("bind /dev/{name}"))?;
    }
    let (shm, pts) = (dev.join("shm"), dev.join("pts"));
    fs::create_dir(&shm)?;
    fs::create_dir(&pts)?;
    tmpfs(&shm, MsFlags::MS_NODEV | MsFlags::MS_NOEXEC, "mode=1777,size=65536k")?; // docker's size
    // Terminals belong to group tty (5), which exists only with a subuid range.
    let devpts = |opts| mount(Some("devpts"), &pts, Some("devpts"), MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC, Some(opts));
    devpts("newinstance,ptmxmode=0666,mode=0620,gid=5").or_else(|_| devpts("newinstance,ptmxmode=0666,mode=0620")).context("mount /dev/pts")?;
    for (name, to) in [("ptmx", "pts/ptmx"), ("fd", "/proc/self/fd"), ("stdin", "/proc/self/fd/0"), ("stdout", "/proc/self/fd/1"), ("stderr", "/proc/self/fd/2")] {
        std::os::unix::fs::symlink(to, dev.join(name))?;
    }
    Ok(())
}

/// `lower` (one directory, or several with the topmost first and `:` between) under `scratch`'s writable upper/.
pub fn mount_overlay(lower: &str, scratch: &Path) -> Result<PathBuf> {
    let merged = scratch.join("merged");
    // shortcut: lowerdir paths containing ',' or ':' break the option string; data dirs don't have them.
    let opts = format!("lowerdir={lower},upperdir={},workdir={},userxattr", scratch.join("upper").display(), scratch.join("work").display());
    if opts.len() >= 4096 {
        bail!("too many layers: the kernel takes one page of mount options");
    }
    mount(Some("overlay"), &merged, Some("overlay"), MsFlags::empty(), Some(opts.as_str())).context("mount overlay (needs Linux 5.11+)")?;
    Ok(merged)
}

/// Image `User` → ids, read from the container's own /etc/passwd and /etc/group (we've pivoted already).
fn resolve_user(spec: &str) -> Result<(nix::unistd::Uid, nix::unistd::Gid)> {
    let read = |f| fs::read_to_string(f).unwrap_or_default();
    let (uid, gid) = user_ids(spec, &read("/etc/passwd"), &read("/etc/group"))?;
    Ok((nix::unistd::Uid::from_raw(uid), nix::unistd::Gid::from_raw(gid)))
}

/// `name-or-uid[:group-or-gid]` → (uid, gid), with the text of passwd and group files.
pub fn user_ids(spec: &str, passwd: &str, groups: &str) -> Result<(u32, u32)> {
    let (user, group) = spec.split_once(':').map_or((spec, None), |(u, g)| (u, Some(g)));
    let (uid, primary) = lookup_user(passwd, user).with_context(|| format!("user {user} not in the image's /etc/passwd"))?;
    let gid = match group {
        Some(g) => lookup_id(groups, g, 2).with_context(|| format!("group {g} not in the image's /etc/group"))?,
        None => primary,
    };
    Ok((uid, gid))
}

/// (uid, primary gid) for a name or number; an unknown number is allowed, with gid = uid like docker.
fn lookup_user(passwd: &str, user: &str) -> Option<(u32, u32)> {
    let by_entry = passwd.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f.len() > 3 && (f[0] == user || f[2] == user));
    match by_entry {
        Some(f) => Some((f[2].parse().ok()?, f[3].parse().ok()?)),
        None => user.parse().ok().map(|id| (id, id)),
    }
}

fn home(passwd: &str, uid: u32) -> &str {
    let entry = passwd.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f.len() > 5 && f[2].parse() == Ok(uid));
    entry.map(|f| f[5]).filter(|h| !h.is_empty()).unwrap_or(if uid == 0 { "/root" } else { "/" })
}

/// Numeric id of a name or number in a passwd/group-style file (`field` = column of the id).
fn lookup_id(file: &str, name: &str, field: usize) -> Option<u32> {
    name.parse().ok().or_else(|| file.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f[0] == name)?.get(field)?.parse().ok())
}

/// Resolve an absolute container path under root, creating what's missing, refusing `..` and symlinks
/// so an image can't steer our mounts or file creation onto the host.
fn ctr_path(root: &Path, ctr: &str, dir: bool) -> Result<PathBuf> {
    let parts: Vec<_> = Path::new(ctr).components().filter(|c| !matches!(c, Component::RootDir | Component::CurDir)).collect();
    let mut p = root.to_path_buf();
    for (i, c) in parts.iter().enumerate() {
        let Component::Normal(name) = c else { bail!("{ctr}: `..` not allowed") };
        p.push(name);
        let last = i + 1 == parts.len();
        match p.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() => bail!("{ctr}: {} is a symlink in the image", p.display()),
            Ok(_) => {}
            Err(_) => {
                let made = if last && !dir { fs::File::create_new(&p).map(drop) } else { fs::create_dir(&p) };
                match made {
                    // Another replica sharing this rootfs created it first.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && !p.is_symlink() => {}
                    r => r.with_context(|| format!("create {}", p.display()))?,
                }
            }
        }
    }
    Ok(p)
}

/// Bind `host` with all that is mounted under it, all of it read-only if `ro`.
fn mount_volume(host: &Path, target: &Path, ro: bool) -> Result<()> {
    let bind = |flags| mount(Some(host), target, None::<&str>, MsFlags::MS_BIND | flags, None::<&str>);
    bind(MsFlags::MS_REC)?;
    if !ro {
        return Ok(());
    }
    let path = CString::new(target.as_os_str().as_encoded_bytes())?;
    let attr = [libc::MOUNT_ATTR_RDONLY, 0, 0, 0]; // struct mount_attr: set, clear, propagation, userns
    let r = unsafe { libc::syscall(libc::SYS_mount_setattr, libc::AT_FDCWD, path.as_ptr(), libc::AT_RECURSIVE, &attr, size_of_val(&attr)) };
    match nix::errno::Errno::result(r) {
        // Linux before 5.12: a remount reaches only the top mount, so leave the others out. The kernel refuses that if it would uncover what they hide.
        Err(nix::errno::Errno::ENOSYS) => {
            umount2(target, MntFlags::MNT_DETACH)?;
            bind(MsFlags::empty()).context("read-only with other mounts under it needs Linux 5.12+")?;
            remount_ro(target)
        }
        r => Ok(r.map(drop).context("make it read-only")?),
    }
}

/// Close every descriptor above stderr. Ours close on exec, but one that our caller left open is a way out of the container.
/// Async-signal-safe.
pub fn close_inherited() -> Result<()> {
    let r = unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) };
    nix::errno::Errno::result(r).map(drop).context("close inherited files (needs Linux 5.9+)")
}

/// Let this process and all it starts execute only files under its root. Otherwise /proc/self/exe starts the host's
/// forge in the container, whose root could then change the mode of that file through /proc/PID/exe. With Landlock,
/// which also keeps the container's processes out of those that `exec` and health checks start. Only makes system calls.
pub fn exec_only_inside() -> Result<()> {
    #[repr(C, packed)]
    struct Beneath {
        allowed: u64,
        parent: libc::c_int,
    }
    // A ruleset that doesn't handle REFER refuses every rename or link into another directory, with EXDEV: allow it
    // everywhere. Landlock's first version (Linux < 5.19) can't, so it would break apps such as Redis: go without.
    const EXECUTE_REFER: u64 = 1 | 1 << 13;
    let abi = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u64>(), 0usize, 1) };
    let ruleset = if abi >= 2 { unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &EXECUTE_REFER, 8usize, 0) } } else { -1 };
    if ruleset < 0 {
        // shortcut: without Landlock 2 (Linux < 5.19, not enabled, or filtered) forge can start itself in the container; refuse to run then if that matters.
        return Ok(());
    }
    let ruleset = unsafe { std::os::fd::OwnedFd::from_raw_fd(ruleset as i32) };
    let root = nix::fcntl::open("/", nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_CLOEXEC, nix::sys::stat::Mode::empty()).context("open /")?;
    let rule = Beneath { allowed: EXECUTE_REFER, parent: root.as_raw_fd() };
    let r = unsafe { libc::syscall(libc::SYS_landlock_add_rule, ruleset.as_raw_fd(), 1, &rule, 0) };
    nix::errno::Errno::result(r).context("landlock_add_rule")?;
    let r = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0) };
    nix::errno::Errno::result(r).map(drop).context("landlock_restrict_self")
}

/// In a user namespace a bind remount must keep the flags the kernel locked on the source mount.
fn remount_ro(target: &Path) -> Result<()> {
    let have = statvfs(target)?.flags();
    let mut flags = MsFlags::MS_REMOUNT | MsFlags::MS_BIND | MsFlags::MS_RDONLY;
    for (fs, ms) in [
        (FsFlags::ST_NOSUID, MsFlags::MS_NOSUID),
        (FsFlags::ST_NODEV, MsFlags::MS_NODEV),
        (FsFlags::ST_NOEXEC, MsFlags::MS_NOEXEC),
        (FsFlags::ST_NOATIME, MsFlags::MS_NOATIME),
        (FsFlags::ST_NODIRATIME, MsFlags::MS_NODIRATIME),
        #[cfg(not(target_env = "musl"))] // not in its statvfs; a remount without an atime flag keeps the old one
        (FsFlags::ST_RELATIME, MsFlags::MS_RELATIME),
    ] {
        if have.contains(fs) {
            flags |= ms;
        }
    }
    mount(None::<&str>, target, None::<&str>, flags, None::<&str>)?;
    Ok(())
}

/// remove_dir_all, but first make dirs writable: overlayfs leaves a 0000 `work/work`.
pub fn rm_rf(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fn open_up(p: &Path) {
        if p.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
            for e in fs::read_dir(p).into_iter().flatten().flatten() {
                open_up(&e.path());
            }
        }
    }
    if fs::remove_dir_all(p).is_err() {
        open_up(p);
        if let Err(e) = fs::remove_dir_all(p) {
            eprintln!("forge: could not clean {}: {e}", p.display());
        }
    }
}

/// Bring `lo` up so localhost works inside the empty network namespace. Best effort.
fn loopback_up() {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return;
        }
        let mut ifr: libc::ifreq = std::mem::zeroed();
        for (d, s) in ifr.ifr_name.iter_mut().zip(b"lo\0") {
            *d = *s as libc::c_char;
        }
        ifr.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &ifr);
        libc::close(fd);
    }
}

/// Ubuntu 23.10+ lets unprivileged processes create a user namespace but strips its capabilities.
fn userns_hint() -> String {
    match fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") {
        Ok(v) if v.trim() == "1" => {
            let exe = std::env::current_exe().unwrap_or_else(|_| "/path/to/forge".into());
            format!(
                "\nhint: AppArmor blocks unprivileged user namespaces. Allow forge once (needs root):\n  \
                 printf 'abi <abi/4.0>,\\ninclude <tunables/global>\\nprofile forge {} flags=(unconfined) {{\\n  userns,\\n}}\\n' \
                 | sudo tee /etc/apparmor.d/forge && sudo apparmor_parser -r /etc/apparmor.d/forge",
                exe.display()
            )
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    /// /bin/false, opened before the chroot, stands for the host's forge behind /proc/self/exe.
    #[test]
    fn executes_only_files_under_its_root() {
        use std::os::fd::AsRawFd;
        if unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, 0usize, 0usize, 1) } < 2 {
            return eprintln!("no Landlock, skipping");
        }
        let outside = std::fs::File::open("/bin/false").unwrap();
        let dir = std::env::temp_dir();
        let argv = [c"false".as_ptr(), std::ptr::null()];
        match unsafe { super::fork() }.unwrap() {
            super::ForkResult::Child => unsafe {
                let ok = super::unshare(super::CloneFlags::CLONE_NEWUSER).is_ok() && nix::unistd::chroot(&dir).is_ok() && super::exec_only_inside().is_ok();
                libc::fexecve(outside.as_raw_fd(), argv.as_ptr(), argv[1..].as_ptr());
                libc::_exit(if ok && *libc::__errno_location() == libc::EACCES { 0 } else { 2 })
            },
            super::ForkResult::Parent { child } => assert_eq!(super::waitpid(child, None).unwrap(), super::WaitStatus::Exited(child, 0)),
        }
    }

    /// A file the kernel can't run is an error, not a /bin/sh script, by path or by name; a name is looked up past
    /// PATH entries that don't have it.
    #[test]
    fn exec_refuses_what_the_kernel_cant_run() {
        use nix::errno::Errno;
        use std::ffi::CString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("forge-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notelf");
        std::fs::write(&file, "exit 3\n").unwrap(); // no #!: glibc's execvp would run it with /bin/sh, and exit 3
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([std::path::Path::new("/nonexistent"), &dir]).unwrap();
        let by_path = [CString::new(file.to_str().unwrap()).unwrap()];
        let (by_name, missing) = ([CString::from(c"notelf")], [CString::from(c"forge-missing")]);
        match unsafe { super::fork() }.unwrap() {
            super::ForkResult::Child => {
                let ok = super::exec_in(&by_path, &path) == Errno::ENOEXEC
                    && super::exec_in(&by_name, &path) == Errno::ENOEXEC
                    && super::exec_in(&missing, &path) == Errno::ENOENT;
                unsafe { libc::_exit(if ok { 0 } else { 2 }) }
            }
            super::ForkResult::Parent { child } => {
                let status = super::waitpid(child, None).unwrap();
                std::fs::remove_dir_all(&dir).unwrap();
                assert_eq!(status, super::WaitStatus::Exited(child, 0));
            }
        }
    }

    /// Redis moves its new append-only file into a subdirectory; Landlock refuses that unless it allows REFER.
    #[test]
    fn files_still_move_between_directories() {
        let dir = std::env::temp_dir().join(format!("forge-refer-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("f"), "x").unwrap();
        match unsafe { super::fork() }.unwrap() {
            super::ForkResult::Child => unsafe {
                let ok = super::unshare(super::CloneFlags::CLONE_NEWUSER).is_ok() && super::exec_only_inside().is_ok() && std::fs::rename(dir.join("f"), dir.join("sub/f")).is_ok();
                libc::_exit(if ok { 0 } else { 2 })
            },
            super::ForkResult::Parent { child } => {
                let status = super::waitpid(child, None).unwrap();
                std::fs::remove_dir_all(&dir).unwrap();
                assert_eq!(status, super::WaitStatus::Exited(child, 0));
            }
        }
    }

    /// Replicas share a rootfs dir, so several runs create the same mount points at once.
    #[test]
    fn concurrent_runs_create_the_same_paths() {
        let root = std::env::temp_dir().join(format!("forge-test-race-{}", std::process::id()));
        for i in 0..200 {
            let root = root.join(i.to_string());
            std::fs::create_dir_all(&root).unwrap();
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        start.wait();
                        super::ctr_path(&root, "/etc/resolv.conf", false).unwrap();
                    });
                }
            });
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resolves_image_users() {
        let passwd = "root:x:0:0::/root:/bin/sh\nnginx:x:101:101::/var/cache/nginx:/sbin/nologin\n";
        assert_eq!(super::lookup_user(passwd, "nginx"), Some((101, 101)));
        assert_eq!(super::lookup_user(passwd, "101"), Some((101, 101)));
        assert_eq!(super::lookup_user(passwd, "65532"), Some((65532, 65532)));
        assert_eq!(super::lookup_user(passwd, "nobody"), None);
        assert_eq!(super::lookup_id("wheel:x:10:\n", "wheel", 2), Some(10));
        assert_eq!(super::lookup_id("", "42", 2), Some(42));
    }

    #[test]
    fn parses_subid_lines() {
        let t = "root:1:2\nbob:100000:65536\n1000:200000:10\nzero:5:0\n";
        assert_eq!(super::parse_subid(t, "bob", 1), Some((100000, 65536)));
        assert_eq!(super::parse_subid(t, "nobody", 1000), Some((200000, 10)));
        assert_eq!(super::parse_subid(t, "zero", 7), None);
        assert_eq!(super::parse_subid(t, "eve", 7), None);
    }
}
