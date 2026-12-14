//! Needs a rootfs: FASTCON_TEST_ROOTFS=/path/to/alpine cargo test. Skipped when unset.
#![cfg(target_os = "linux")]
use std::process::Command;

fn run(args: &[&str]) -> Option<i32> {
    let root = std::env::var("FASTCON_TEST_ROOTFS").ok()?;
    let status = Command::new(env!("CARGO_BIN_EXE_fastcon"))
        .args(["run", &root, "--"]).args(args).status().unwrap();
    Some(status.code().unwrap())
}

#[test]
fn exit_codes_and_isolation() {
    let Some(ok) = run(&["/bin/true"]) else { return eprintln!("FASTCON_TEST_ROOTFS unset, skipping") };
    assert_eq!(ok, 0);
    assert_eq!(run(&["/bin/false"]), Some(1));
    assert_eq!(run(&["/bin/sh", "-c", "exit 42"]), Some(42));
    assert_eq!(run(&["/bin/sh", "-c", "[ $$ = 2 ] && [ $(id -u) = 0 ] && [ $(hostname) = fastcon ]"]), Some(0));
    assert_eq!(run(&["/no/such/cmd"]), Some(127));
    assert_eq!(run(&["/bin/sh", "-c", "kill -TERM $$; sleep 5"]), Some(128 + 15), "SIGTERM works: fastcon is PID 1, not the command");
}
