//! The system call filter every container command runs under. Container root keeps its capabilities in its
//! own user namespace, so this blocks what would let it reach rarely used kernel code: nested namespaces and
//! mounts, kernel modules, BPF, io_uring, keyrings and typing into the user's terminal.

use anyhow::{Context, Result};
use libc::{BPF_ABS, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W, sock_filter};
use std::sync::LazyLock;

// shortcut: a list of what is refused, not of what is allowed, so a new kernel's calls pass until listed; turn it around to contain hostile code.
const DENIED: &[libc::c_long] = &[
    libc::SYS_acct, libc::SYS_add_key, libc::SYS_bpf, libc::SYS_clock_adjtime, libc::SYS_clock_settime,
    libc::SYS_delete_module, libc::SYS_finit_module, libc::SYS_fsconfig, libc::SYS_fsmount, libc::SYS_fsopen,
    libc::SYS_fspick, libc::SYS_init_module, libc::SYS_io_uring_enter, libc::SYS_io_uring_register,
    libc::SYS_io_uring_setup, libc::SYS_kexec_file_load, libc::SYS_kexec_load, libc::SYS_keyctl, libc::SYS_mount,
    libc::SYS_mount_setattr, libc::SYS_move_mount, libc::SYS_open_by_handle_at, libc::SYS_open_tree,
    libc::SYS_perf_event_open, libc::SYS_pivot_root, libc::SYS_quotactl, libc::SYS_quotactl_fd, libc::SYS_reboot,
    libc::SYS_request_key, libc::SYS_setns, libc::SYS_settimeofday, libc::SYS_swapoff, libc::SYS_swapon,
    libc::SYS_umount2, libc::SYS_unshare, libc::SYS_userfaultfd,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_ioperm,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_iopl,
];

/// AUDIT_ARCH_* of this machine.
#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xc000_00b7;
#[cfg(target_arch = "riscv64")]
const ARCH: u32 = 0xc000_00f3;

/// Every CLONE_NEW* flag that clone() takes.
const NAMESPACES: u32 = (libc::CLONE_NEWNS | libc::CLONE_NEWCGROUP | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC | libc::CLONE_NEWUSER | libc::CLONE_NEWPID | libc::CLONE_NEWNET) as u32;
const TIOCLINUX: u32 = 0x541c;

// Offsets in struct seccomp_data; of an argument, its low half.
const NR: u32 = 0;
const ARCH_AT: u32 = 4;
const ARG0: u32 = 16;
const ARG1: u32 = 24;

static FILTER: LazyLock<Vec<sock_filter>> = LazyLock::new(|| {
    let op = |code: u32, k: u32, jt: u8, jf: u8| sock_filter { code: code as u16, jt, jf, k };
    let load = |at| op(BPF_LD | BPF_W | BPF_ABS, at, 0, 0);
    let ret = |action| op(BPF_RET | BPF_K, action, 0, 0);
    let is = |test, k, jt, jf| op(BPF_JMP | test | BPF_K, k, jt, jf);
    let allow = || ret(libc::SECCOMP_RET_ALLOW);
    let deny = || ret(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
    let missing = || ret(libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32);

    // Another architecture (32-bit programs) numbers its calls differently, which would dodge the list.
    let mut f = vec![load(ARCH_AT), is(BPF_JEQ, ARCH, 1, 0), missing(), load(NR)];
    if cfg!(target_arch = "x86_64") {
        f.extend([is(BPF_JGE, 0x4000_0000, 0, 1), missing()]); // x32
    }
    for nr in DENIED {
        f.extend([is(BPF_JEQ, *nr as u32, 0, 1), deny()]);
    }
    // clone3's flags are behind a pointer; without it, libc falls back to clone.
    f.extend([is(BPF_JEQ, libc::SYS_clone3 as u32, 0, 1), missing()]);
    f.extend([is(BPF_JEQ, libc::SYS_clone as u32, 0, 4), load(ARG0), is(BPF_JSET, NAMESPACES, 0, 1), deny(), allow()]);
    f.extend([is(BPF_JEQ, libc::SYS_ioctl as u32, 0, 5), load(ARG1), is(BPF_JEQ, libc::TIOCSTI as u32, 1, 0), is(BPF_JEQ, TIOCLINUX, 0, 1), deny(), allow()]);
    f.extend([is(BPF_JEQ, libc::SYS_socket as u32, 0, 5), load(ARG0), is(BPF_JEQ, libc::AF_ALG as u32, 1, 0), is(BPF_JEQ, libc::AF_VSOCK as u32, 0, 1), deny(), allow()]);
    f.push(allow());
    f
});

/// Build the filter now, so `install` only makes system calls (after a fork in a multithreaded process).
pub fn prepare() {
    LazyLock::force(&FILTER);
}

/// Filter this process and all it starts, for good. Needs CAP_SYS_ADMIN in our user namespace, which
/// spares us no_new_privs: that would break `su` and `sudo` in containers.
pub fn install() -> Result<()> {
    let prog = libc::sock_fprog { len: FILTER.len() as u16, filter: FILTER.as_ptr().cast_mut() };
    let r = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER as libc::c_ulong, &prog as *const libc::sock_fprog) };
    nix::errno::Errno::result(r).map(drop).context("install the system call filter (needs a kernel with CONFIG_SECCOMP_FILTER)")
}
