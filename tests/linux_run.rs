//! Needs a rootfs: FORGE_TEST_ROOTFS=/path/to/alpine cargo test. Skipped when unset.
#![cfg(target_os = "linux")]
use std::process::Command;

fn run(args: &[&str]) -> Option<i32> {
    let root = std::env::var("FORGE_TEST_ROOTFS").ok()?;
    let status = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["run", &root, "--"]).args(args).status().unwrap();
    Some(status.code().unwrap())
}

#[test]
fn exit_codes_and_isolation() {
    let Some(ok) = run(&["/bin/true"]) else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    assert_eq!(ok, 0);
    assert_eq!(run(&["/bin/false"]), Some(1));
    assert_eq!(run(&["/bin/sh", "-c", "exit 42"]), Some(42));
    assert_eq!(run(&["/bin/sh", "-c", "[ $$ = 2 ] && [ $(id -u) = 0 ] && [ $(hostname) = forge ]"]), Some(0));
    assert_eq!(run(&["/no/such/cmd"]), Some(127));
    assert_eq!(run(&["/bin/sh", "-c", "kill -TERM $$; sleep 5"]), Some(128 + 15), "SIGTERM works: forge is PID 1, not the command");
}

/// One shell script per container; the exit code says which check failed.
fn sh(opts: &[&str], script: &str) -> Option<(bool, String)> {
    let root = std::env::var("FORGE_TEST_ROOTFS").ok()?;
    let out = Command::new(env!("CARGO_BIN_EXE_forge")).env("HOST_SECRET", "x").arg("run").args(opts).args([&root, "--", "/bin/sh", "-c", script]).output().unwrap();
    Some((out.status.success(), String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()))
}

#[test]
fn dev_has_what_programs_expect() {
    let script = "set -ex; echo x > /dev/shm/x; [ -c /dev/pts/ptmx ]; echo through > /dev/stdout; [ \"$(echo in | cat /dev/fd/0)\" = in ]
        : < /dev/ptmx; echo gone > /dev/null; [ -s /sys/devices/system/cpu/possible ]; ! touch /sys/x; [ $(stat -c %a /dev/shm) = 1777 ]";
    let Some((ok, out)) = sh(&[], script) else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    assert!(ok && out.contains("through"), "{out}");
}

#[test]
fn port_forwarder_does_not_expose_the_host() {
    // Process 2 forwards the ports, from the host's side of the mounts.
    let script = "sleep 0.2; [ -d /proc/2 ] || exit 1; ! ls /proc/2/root/ && ! ls /proc/2/cwd/ && ! ls /proc/2/fd/";
    let Some((ok, out)) = sh(&["-p", "127.0.0.1:0:80"], script) else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    assert!(ok, "{out}");
}

#[test]
fn dangerous_system_calls_are_refused() {
    let script = "grep -q 'Seccomp:.*2' /proc/self/status && grep -q 'Seccomp:.*2' /proc/1/status && ! mount -t tmpfs x /mnt && ! unshare -U true && ! umount /proc";
    let Some((ok, out)) = sh(&[], script) else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    assert!(ok, "{out}");
}

#[test]
fn host_environment_stays_outside() {
    let Some((ok, out)) = sh(&["-e", "MINE=1"], "! cat /proc/*/environ | grep HOST_SECRET && [ $MINE = 1 ]") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    assert!(ok, "{out}");
}

#[test]
fn named_volume_is_kept_for_the_next_run_with_that_name() {
    let Ok(root) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let data = std::env::temp_dir().join(format!("forge-volume-{}", std::process::id()));
    let run = |name: &str, volume: &str, script: &str| {
        let args = ["run", "--name", name, "-v", volume, &root, "--", "/bin/sh", "-c", script];
        Command::new(env!("CARGO_BIN_EXE_forge")).env("XDG_DATA_HOME", &data).args(args).status().unwrap().success()
    };
    assert!(run("db", "data:/data", "echo kept > /data/x"));
    assert!(run("db", "data:/data:ro", "grep kept /data/x && ! touch /data/y"));
    assert!(run("other", "data:/data", "! [ -e /data/x ]"), "another name has its own volume");
    assert!(!run("../db", "data:/data", "true"), "the name can't lead out of the volumes directory");
    assert!(!run("db", "bad:data", "true") && !data.join("forge/volumes/db/bad").exists(), "a bad argument makes no volume");
    std::fs::remove_dir_all(&data).unwrap();
}
