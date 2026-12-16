//! `forge dev` end to end. Needs a rootfs: FORGE_TEST_ROOTFS=/path/to/alpine cargo test. Skipped when unset.
#![cfg(target_os = "linux")]
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Dev(Child, PathBuf);

impl Dev {
    fn log(&self) -> String {
        fs::read_to_string(&self.1).unwrap()
    }
    fn wait(&self, what: &str) {
        let start = Instant::now();
        while !self.log().contains(what) {
            assert!(start.elapsed() < Duration::from_secs(40), "no {what:?} in:\n{}", self.log());
            sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Dev {
    fn drop(&mut self) {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(self.0.id() as i32), nix::sys::signal::SIGTERM);
        let _ = self.0.wait();
    }
}

/// `app`'s build reads `msg`, then takes a second, and leaves another file each time. `side` writes a file in its
/// watched directory at each start, before it is healthy.
#[test]
fn edits_during_a_rebuild_are_not_lost() {
    let Ok(rootfs) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let tmp = std::env::temp_dir().join(format!("forge-e2e-dev-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    for d in ["app", "side"] {
        fs::create_dir_all(tmp.join(d)).unwrap();
        fs::write(tmp.join(d).join("msg"), format!("{d}-one\n")).unwrap();
    }
    let step = "echo build >> ../builds; mkdir -p rootfs; cp -r \\\"$FORGE_TEST_ROOTFS\\\"/. rootfs/; cp msg rootfs/msg; sleep 1; date +%N > stamp";
    fs::write(tmp.join("app/forge.build.toml"), format!("[build.a]\ncmd = \"{step}\"\ninputs = [\"msg\"]\noutputs = [\"rootfs\"]\n")).unwrap();
    let toml = format!(
        "[services.e2e-app]\nbuild = \"app\"\ncmd = [\"/bin/sh\", \"-c\", \"cat /msg; exec sleep 1000\"]\n\
         [services.e2e-side]\nimage = \"{rootfs}\"\nwatch = [\"side\"]\nvolumes = [\"./side:/side\"]\nhealth = {{ cmd = [\"test\", \"-e\", \"/dev/shm/up\"], interval_secs = 1, retries = 9 }}\n\
         cmd = [\"/bin/sh\", \"-c\", \"cat /side/msg; echo x >> /side/log; touch /dev/shm/up; exec sleep 1000\"]\n"
    );
    fs::write(tmp.join("forge.toml"), toml).unwrap();
    let builds = || fs::read_to_string(tmp.join("builds")).unwrap_or_default().lines().count();
    let until = |n| {
        let start = Instant::now();
        while builds() < n {
            assert!(start.elapsed() < Duration::from_secs(40), "build {n} didn't start");
            sleep(Duration::from_millis(20));
        }
        sleep(Duration::from_millis(600)); // `msg` has been read by now
    };
    let log = tmp.join("log");
    let out = fs::File::create(&log).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.args(["dev", "-f"]).arg(tmp.join("forge.toml")).env("XDG_DATA_HOME", tmp.join("data")).stdin(Stdio::null());
    let dev = Dev(cmd.stdout(out.try_clone().unwrap()).stderr(out).spawn().unwrap(), log);

    until(1);
    fs::write(tmp.join("app/msg"), "app-two\n").unwrap();
    dev.wait("app-two"); // saved during the first build
    dev.wait("side-one");
    dev.wait("changes at each restart"); // side's own writes don't go on for ever
    assert_eq!(builds(), 2);

    fs::write(tmp.join("app/msg"), "app-three\n").unwrap();
    until(3);
    fs::write(tmp.join("app/msg"), "app-four\n").unwrap();
    fs::write(tmp.join("side/msg"), "side-two\n").unwrap();
    dev.wait("app-four");
    dev.wait("side-two");
    sleep(Duration::from_secs(5));
    let (log, n) = (dev.log(), builds());
    assert_eq!(n, 4, "what the build writes doesn't start another:\n{log}");
    assert!(log.matches("started e2e-side").count() <= 8, "{log}");
    sleep(Duration::from_secs(2));
    assert_eq!(dev.log(), log, "it came to rest");
    drop(dev);
    let _ = Command::new(env!("CARGO_BIN_EXE_forge")).args(["unshare", "--", "rm", "-rf"]).arg(&tmp).status();
}
