//! The capabilities that a container's commands have: Docker's default set, and what `cap_add` adds.
//! PID 1 keeps them all and only limits its bounding set. So the kernel lets no command look into PID 1, whose
//! /proc/1/exe is the host's forge binary, and `forge exec` and health checks find there what they may have.

use anyhow::{Context, Result};

/// By number, from 0.
const NAMES: [&str; 41] = [
    "CHOWN", "DAC_OVERRIDE", "DAC_READ_SEARCH", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID", "SETPCAP", "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE", "NET_BROADCAST", "NET_ADMIN", "NET_RAW", "IPC_LOCK", "IPC_OWNER", "SYS_MODULE", "SYS_RAWIO", "SYS_CHROOT",
    "SYS_PTRACE", "SYS_PACCT", "SYS_ADMIN", "SYS_BOOT", "SYS_NICE", "SYS_RESOURCE", "SYS_TIME", "SYS_TTY_CONFIG", "MKNOD", "LEASE",
    "AUDIT_WRITE", "AUDIT_CONTROL", "SETFCAP", "MAC_OVERRIDE", "MAC_ADMIN", "SYSLOG", "WAKE_ALARM", "BLOCK_SUSPEND", "AUDIT_READ",
    "PERFMON", "BPF", "CHECKPOINT_RESTORE",
];

/// Docker's: chown, dac_override, fowner, fsetid, kill, setgid, setuid, setpcap, net_bind_service, net_raw,
/// sys_chroot, mknod, audit_write and setfcap.
pub const DEFAULT: u64 = 0xa804_25fb;
#[cfg(feature = "cri")]
pub const ALL: u64 = (1 << NAMES.len()) - 1;

/// `NET_ADMIN`, `cap_net_admin` and the like, as a bit.
pub fn parse(name: &str) -> Result<u64> {
    let upper = name.to_ascii_uppercase();
    let short = upper.strip_prefix("CAP_").unwrap_or(&upper);
    let n = NAMES.iter().position(|n| *n == short).with_context(|| format!("unknown capability {name:?}: want a name such as NET_ADMIN"))?;
    Ok(1 << n)
}

/// The default set and `add`.
pub fn with(add: &[String]) -> Result<u64> {
    add.iter().try_fold(DEFAULT, |set, name| Ok(set | parse(name)?))
}

/// Take all but `set` from what this process's programs can ever get, not from what it has itself. Only makes system calls.
#[cfg(target_os = "linux")]
pub fn bound(set: u64) -> nix::Result<()> {
    for n in (0..64).filter(|n| set & 1 << n == 0) {
        if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, n as libc::c_ulong, 0, 0, 0) } != 0 {
            match nix::errno::Errno::last() {
                nix::errno::Errno::EINVAL => break, // past the last one this kernel has
                e => return Err(e),
            }
        }
    }
    Ok(())
}

/// Give up all capabilities but `set`, which another user than root doesn't have either. Do it last, right before the
/// command starts. Only makes system calls.
#[cfg(target_os = "linux")]
pub fn keep(set: u64) -> nix::Result<()> {
    let set = if nix::unistd::geteuid().is_root() { set } else { 0 };
    let (low, high) = (set as u32, (set >> 32) as u32);
    let header = [0x2008_0522u32, 0]; // struct cap_user_header: version 3, this process
    // Effective, permitted, inheritable. The ambient set can't have what isn't in the last.
    let data = [[low, low, 0], [high, high, 0]];
    nix::errno::Errno::result(unsafe { libc::syscall(libc::SYS_capset, &header, &data) }).map(drop)
}

/// What the commands of the container with this PID 1 may have.
#[cfg(target_os = "linux")]
pub fn of(init: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{init}/status")).ok()?;
    u64::from_str_radix(status.lines().find_map(|l| l.strip_prefix("CapBnd:"))?.trim(), 16).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_capabilities() {
        let docker = ["chown", "dac_override", "fowner", "fsetid", "kill", "setgid", "setuid", "setpcap", "net_bind_service", "net_raw", "sys_chroot", "mknod", "audit_write", "setfcap"];
        assert_eq!(docker.iter().map(|n| super::parse(n).unwrap()).sum::<u64>(), super::DEFAULT);
        assert_eq!(super::with(&["CAP_NET_ADMIN".into(), "CHECKPOINT_RESTORE".into()]).unwrap(), super::DEFAULT | 1 << 12 | 1 << 40);
        assert!(super::parse("ALL").is_err() && super::parse("").is_err());
    }
}
