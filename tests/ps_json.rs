//! `forge ps --json` on a fixture state directory.
#![cfg(target_os = "linux")]
use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Stdio};

#[test]
fn lists_projects_as_json() {
    let data = std::env::temp_dir().join(format!("forge-ps-json-{}", std::process::id()));
    let ps = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_forge")).arg("ps").args(args).env("XDG_DATA_HOME", &data).output().unwrap();
    let list = || {
        let out = ps(&["--json"]);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(list(), json!([]));

    // Stands in for the controller and the replicas: alive, with the names forge looks for in its argv.
    let mut live = Command::new("sh").args(["-c", "read x", "up", "api-1", "api-2"]).stdin(Stdio::piped()).spawn().unwrap();
    let pid = live.id();
    let port = "127.0.0.1:18090->127.0.0.1:4242->8080";
    let replica = |name: &str, pid: u32, spec: &str| json!({"name": name, "service": "api", "pid": pid, "spec": spec, "health": "healthy", "ports": [port], "cgroup": null});
    let write = |project: &str, state: Value| {
        let dir = data.join("forge/orch").join(project);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("state.json"), state.to_string()).unwrap();
    };
    let replicas = json!([replica("api-1", pid, "new"), replica("api-2", pid, "old"), replica("api-3", pid, "new")]);
    write("demo", json!({"controller": pid, "file": "/abs/forge.toml", "desired": {"api": [2, "new"]}, "replicas": replicas,
        "failing": {"api": {"count": 5, "reason": "crashed, exit status: 1", "output": "no DB", "retry_at": 5}}}));
    write("gone", json!({"controller": u32::MAX, "file": "/gone/forge.toml", "desired": {}, "replicas": []}));
    fs::create_dir_all(data.join("forge/orch/log-only")).unwrap(); // no state.json: not listed
    let got = list();
    drop(live.stdin.take());
    live.wait().unwrap();

    let row = |name: &str, state: &str, old: bool| json!({"service": "api", "name": name, "pid": pid, "state": state, "old": old, "ports": [port], "image": null, "volumes": null});
    assert_eq!(
        got,
        json!([
            {"project": "demo", "file": "/abs/forge.toml", "running": true, "created": false, "services": {"api": 2},
             "replicas": [row("api-1", "healthy", false), row("api-2", "healthy", true), row("api-3", "dead", false)],
             "failing": {"api": {"loop": true, "count": 5, "reason": "crashed, exit status: 1", "output": "no DB", "retry_at": 5}}},
            {"project": "gone", "file": "/gone/forge.toml", "running": false, "created": false, "services": {}, "replicas": [], "failing": {}},
        ])
    );
    assert!(!ps(&["--json", "-f", "forge.toml"]).status.success());
    fs::remove_dir_all(data).unwrap();
}
