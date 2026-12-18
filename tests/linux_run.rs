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
fn read_only_volumes_cover_the_mounts_under_them() {
    // /dev is never one mount: /dev/shm is its own, and we may write there.
    let name = format!("forge-ro-{}", std::process::id());
    let script = format!("[ -d /h/shm ] && ! touch /h/shm/{name} && ! touch /h/{name}");
    let Some((ok, out)) = sh(&["-v", "/dev:/h:ro"], &script) else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let leaked = std::fs::remove_file(format!("/dev/shm/{name}")).is_ok();
    assert!(ok && !leaked, "{out}");
}

#[test]
fn inherited_files_stay_outside() {
    let Ok(root) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    // PID 1's matter too: the container's root may open them.
    let script = "! ls /proc/self/fd/7/ && ! ls /proc/1/fd/7/ && echo kept >&2";
    let out = Command::new("sh").args(["-c", "exec 7</; exec \"$0\" run \"$1\" -- /bin/sh -c \"$2\"", env!("CARGO_BIN_EXE_forge"), &root, script]).output().unwrap();
    assert!(out.status.success() && String::from_utf8_lossy(&out.stderr).contains("kept"), "{out:?}");
}

#[test]
fn real_root_cannot_write_kernel_settings() {
    let Ok(root) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    // Run by root of a user namespace, forge maps uid 0 to 0, as it does for the real root.
    let script = "! echo 1 > /proc/sys/net/ipv4/ip_forward && grep -q ' /proc/sysrq-trigger .*[ ,]ro,' /proc/mounts";
    let forge = env!("CARGO_BIN_EXE_forge");
    let out = Command::new(forge).args(["unshare", "--", forge, "run", &root, "--", "/bin/sh", "-c", script]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// How `up` and `dev` hand a service its environment.
#[test]
fn env_by_name_reaches_only_the_container() {
    let Ok(root) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let script = "[ $PASSWORD = s3cret ] && [ $HOST = h ] && [ $LD_PRELOAD = /none.so ] && [ -z \"${UNSET+x}\" ] && ! cat /proc/*/environ | grep FORGE_RUN";
    let out = Command::new(env!("CARGO_BIN_EXE_forge"))
        .envs([("FORGE_RUN_ENV_PASSWORD", "s3cret"), ("PASSWORD", "not this"), ("HOST", "h"), ("FORGE_RUN_ENV_LD_PRELOAD", "/none.so")])
        .args(["run", "--env=PASSWORD", "-e", "HOST", "-e", "UNSET", "-e", "LD_PRELOAD", &root, "--", "/bin/sh", "-c", script])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn commands_have_dockers_capabilities() {
    // Effective, permitted and bounding.
    let script = "grep -c 00000000a80425fb /proc/self/status | grep -qx 3 && grep -qx 'CapInh:.0*' /proc/self/status && ! ip link set lo mtu 1400
        touch /tmp/caps && chown 1:1 /tmp/caps";
    let Some((ok, out)) = sh(&[], script) else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    assert!(ok, "{out}");
    let (ok, out) = sh(&["--cap-add", "net_admin"], "ip link set lo mtu 1400 && grep -q 'CapBnd:.00000000a80435fb' /proc/self/status").unwrap();
    assert!(ok, "{out}");
}

/// `up` passes `cap_add` on, and health checks and `exec` have what the container's commands have.
#[test]
fn capabilities_of_services_exec_and_health_checks() {
    let Ok(root) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let dir = std::env::temp_dir().join(format!("forge-caps-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("out")).unwrap();
    let service = |name: &str, add: &str| format!("[services.{name}]\nimage = '{root}'\ncmd = ['sleep', '100']\nvolumes = ['./out:/mnt']\n{add}
        health = {{ cmd = ['sh', '-c', 'if ip link set lo mtu 1400; then echo may; else echo may not; fi > /mnt/{name}'], interval_secs = 1 }}\n");
    std::fs::write(dir.join("forge.toml"), service("plain", "") + &service("admin", "cap_add = ['NET_ADMIN']")).unwrap();
    let forge = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_forge")).current_dir(&dir).env("XDG_DATA_HOME", dir.join("data")).args(args).output().unwrap();
    let up = forge(&["up", "-d"]);
    let read = |name: &str| std::fs::read_to_string(dir.join("out").join(name)).unwrap_or_default();
    for _ in 0..200 {
        if !read("plain").is_empty() && !read("admin").is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let exec = |replica: &str| forge(&["exec", "-f", "forge.toml", replica, "--", "ip", "link", "set", "lo", "mtu", "1300"]).status.success();
    let seen = (read("plain"), read("admin"), exec("plain-1"), exec("admin-1"));
    let itself = forge(&["exec", "-f", "forge.toml", "plain-1", "--", "/proc/self/exe", "--version"]);
    forge(&["down"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(seen, ("may not\n".into(), "may\n".into(), false, true), "{up:?}");
    assert!(!itself.status.success() && itself.stdout.is_empty(), "forge ran in the container: {itself:?}");
}


#[test]
fn processes_are_limited() {
    let Some((ok, out)) = sh(&[], "[ $(ulimit -u) = 4096 ]") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    assert!(ok, "{out}");
    // Far below the user's own process count: the container's processes alone count.
    let (ok, out) = sh(&["--pids", "30"], "for i in $(seq 10); do sleep 1 & done; wait; ! (for i in $(seq 40); do sleep 1 & done; wait) 2>/dev/null").unwrap();
    assert!(ok, "{out}");
}

#[test]
fn the_hosts_forge_is_out_of_reach() {
    use std::os::unix::fs::PermissionsExt;
    let Ok(root) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    // A copy of its own: the mode of the real one is at stake.
    let dir = std::env::temp_dir().join(format!("forge-exe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let forge = dir.join("forge");
    std::fs::copy(env!("CARGO_BIN_EXE_forge"), &forge).unwrap();
    let mode = || std::fs::metadata(&forge).unwrap().permissions().mode() & 0o7777;
    let before = mode();
    let run = |cmd: &[&str]| Command::new(&forge).args(["run", "-p", "127.0.0.1:0:80", "-v", &format!("{}:/mnt", dir.display()), &root, "--"]).args(cmd).output().unwrap();
    let out = run(&["sh", "-c", "sleep 0.2; [ -d /proc/2 ] && ! chmod 4777 /proc/1/exe && ! chmod 4777 /proc/2/exe"]);
    std::fs::write(dir.join("script"), "#! /proc/self/exe --version\n").unwrap();
    std::fs::set_permissions(dir.join("script"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("/proc/self/exe", dir.join("link")).unwrap();
    let itself = [&["/proc/self/exe", "--version"][..], &["/mnt/link", "--version"], &["/mnt/script"]].map(run);
    let after = mode();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success() && after == before, "{before:o} -> {after:o}, {out:?}");
    assert!(itself.iter().all(|o| o.status.code() == Some(127) && o.stdout.is_empty()), "forge ran in the container: {itself:?}");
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
