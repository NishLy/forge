//! `forge mcp` over real stdio: initialize, tools/list, and a forge_validate_config call.
#![cfg(target_os = "linux")]
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
fn speaks_mcp_over_stdio() {
    let demo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/demo/forge.toml");
    let msgs = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "forge_validate_config", "arguments": {"file": demo}}}),
    ];
    let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for m in &msgs {
        writeln!(stdin, "{m}").unwrap();
    }
    drop(stdin); // EOF ends the server
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let lines: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 3, "one response per request, none for the notification");
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
    let tools = lines[1]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "forge_run" && t["inputSchema"]["required"][0] == "image"));
    assert_eq!(lines[2]["id"], 3);
    assert_eq!(lines[2]["result"]["isError"], false);
    assert_eq!(lines[2]["result"]["content"][0]["text"], "ok: 2 services; start order: cache, api");
}

/// Answers every request with `status` and `location`; gives its URL and the Authorization headers it gets.
fn server(status: u16, location: String) -> (String, std::sync::mpsc::Receiver<Option<String>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let _ = tx.send(req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.to_string()));
            let to = tiny_http::Header::from_bytes("Location", format!("{location}{}", req.url())).unwrap();
            let _ = req.respond(tiny_http::Response::empty(status).with_header(to));
        }
    });
    (url, rx)
}

#[test]
fn remote_token_goes_only_to_its_server() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("forge-mcp-token-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("forge.build.toml"), "[build.a]\ncmd = \"echo a > out\"\noutputs = [\"out\"]\n").unwrap();
    let (theirs, seen) = server(404, String::new());
    let (ours, ours_seen) = server(307, theirs.clone());
    let run = |cmd: &mut Command, url: &str, owner: Option<&str>| {
        let _ = std::fs::remove_dir_all(dir.join("data"));
        cmd.current_dir(&dir).env("XDG_DATA_HOME", dir.join("data")).env("FORGE_REMOTE_TOKEN", "s3cret").env_remove("FORGE_REMOTE_TOKEN_URL");
        cmd.envs(owner.map(|o| ("FORGE_REMOTE_TOKEN_URL", o))).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "forge_build", "arguments": {"remote_cache": url}}});
        let _ = writeln!(child.stdin.take().unwrap(), "{call}");
        let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        assert!(out.contains("1 built"), "{out}");
    };
    let mcp = |url: &str, owner| run(Command::new(env!("CARGO_BIN_EXE_forge")).arg("mcp"), url, owner);
    let cli = |url: &str, owner| run(Command::new(env!("CARGO_BIN_EXE_forge")).args(["build", "--remote-cache", url]), url, owner);
    let token = Some("Bearer s3cret".to_string());
    let all = |rx: &std::sync::mpsc::Receiver<Option<String>>, want: &Option<String>| {
        let got: Vec<_> = rx.try_iter().collect();
        assert!(!got.is_empty() && got.iter().all(|t| t == want), "{got:?}");
    };

    mcp(&theirs, None);
    all(&seen, &None);
    mcp(&theirs, Some(&ours));
    all(&seen, &None);
    cli(&theirs, Some(&ours));
    all(&seen, &None);
    cli(&theirs, None); // the user typed it
    all(&seen, &token);
    mcp(&ours, Some(&format!("{ours}/")));
    all(&ours_seen, &token);
    all(&seen, &None); // redirected there
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tools_keep_to_the_servers_directory() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("forge-mcp-paths-{}", std::process::id()));
    let (base, other) = (dir.join("base"), dir.join("base2"));
    for d in [&base.join("data/forge"), &other] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("forge.toml"), "[services.a]\nimage='x'\ndepends_on=['b']\n[services.b]\nimage='y'\n").unwrap();
    }
    std::os::unix::fs::symlink(&other, base.join("link")).unwrap();
    let call = |flags: &[&str], name: &str, args: Value| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_forge"))
            .arg("mcp").args(flags).current_dir(&base).env("XDG_DATA_HOME", base.join("data"))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        writeln!(child.stdin.take().unwrap(), "{}", json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap();
        let r: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
        (r["result"]["isError"] == false, r["result"]["content"][0]["text"].as_str().unwrap().to_string())
    };
    let validate = |flags: &[&str], file: &Path| call(flags, "forge_validate_config", json!({"file": file}));
    let valid = (true, "ok: 2 services; start order: b, a".to_string());

    let outside = [other.clone(), base.join("link"), base.join("../base2")];
    for p in &outside {
        // Fails before it runs anything, so the image need not exist.
        let volume = |ro: &str| json!({"image": "127.0.0.1:1/none", "cmd": ["true"], "volumes": [format!("{}:/x{ro}", p.display())]});
        for (tool, args) in [
            ("forge_run", volume("")), ("forge_run", volume(":ro")), ("forge_run", json!({"image": p, "cmd": ["true"]})),
            ("forge_build", json!({"dir": p})), ("forge_up", json!({"file": p.join("forge.toml")})), ("forge_down", json!({"file": p.join("forge.toml")})),
        ] {
            let (ok, text) = call(&[], tool, args.clone());
            assert!(!ok && text.contains("--allow-host-paths"), "{tool} {args}: {text}");
        }
        assert_eq!(validate(&["--allow-host-paths"], &p.join("forge.toml")), valid);
    }
    assert_eq!(validate(&[], &base.join("data/forge/forge.toml")), valid);
    std::fs::write(base.join("bad.toml"), "[services.a]\n").unwrap();
    assert!(!validate(&[], Path::new("bad.toml")).0);

    // A volume below the directory works, and changes host files as the tool says.
    if let Ok(rootfs) = std::env::var("FORGE_TEST_ROOTFS") {
        assert!(Command::new("cp").args(["-a", &rootfs]).arg(base.join("rootfs")).status().unwrap().success());
        let args = json!({"image": base.join("rootfs"), "cmd": ["touch", "/x/made"], "volumes": [format!("{}:/x", base.join("data").display())]});
        let (ok, text) = call(&[], "forge_run", args);
        assert!(ok && base.join("data/made").exists(), "{text}");
        assert!(Command::new(env!("CARGO_BIN_EXE_forge")).args(["unshare", "--", "rm", "-rf"]).arg(base.join("rootfs")).status().unwrap().success());
    }
    std::fs::remove_dir_all(dir).unwrap();
}
