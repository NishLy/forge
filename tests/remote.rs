//! End-to-end shared cache and remote execution against `forge cache serve` (the client is Linux only).
#![cfg(target_os = "linux")]
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_forge");
const TOKEN: &str = "e2e-token";

struct Server(Child, String);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start a server on a free port; its first stdout line names the address.
fn serve(dir: &Path, token_file: &Path, extra: &[&str]) -> Server {
    let mut child = Command::new(BIN)
        .args(["cache", "serve", "--listen", "127.0.0.1:0", "--dir"])
        .arg(dir)
        .arg("--token-file")
        .arg(token_file)
        .args(extra)
        .env("GOFLAGS", "-trimpath") // so Go binaries built in different dirs are byte-identical
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let url = line.split_whitespace().find(|w| w.starts_with("http://")).unwrap_or_else(|| panic!("{line}")).to_string();
    Server(child, url)
}

/// Run `forge build` with a fresh or given local cache; returns (stdout, stderr).
fn build(proj: &Path, data: &Path, args: &[&str], token: Option<&str>) -> (String, String) {
    let mut cmd = Command::new(BIN);
    cmd.args(["build", "-j", "4"]).args(args).arg(proj).env("XDG_DATA_HOME", data).env("GOFLAGS", "-trimpath");
    cmd.env_remove("FORGE_REMOTE_TOKEN");
    if let Some(t) = token {
        cmd.env("FORGE_REMOTE_TOKEN", t);
    }
    let out = cmd.output().unwrap();
    let (o, e) = (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned());
    assert!(out.status.success(), "{o}{e}");
    (o, e)
}

const SHELL: &str = r#"
[build.gen]
cmd = "mkdir -p gen && tr a-z A-Z < msg.txt > gen/upper.txt && ln -sf upper.txt gen/link && cp tool.sh gen/tool.sh && chmod 640 gen/upper.txt && mkdir -p gen/empty"
inputs = ["msg.txt", "tool.sh"]
outputs = ["gen"]
[build.use]
cmd = "./gen/tool.sh > used.txt && cat gen/link >> used.txt"
outputs = ["used.txt"]
deps = ["gen"]
[build.where]
cmd = "pwd > where.txt"
outputs = ["where.txt"]
deps = ["use"]
"#;

/// A fresh copy of the shell project and of the Go demo.
fn projects(at: &Path) -> (PathBuf, PathBuf) {
    let (sh, go) = (at.join("sh"), at.join("go"));
    fs::create_dir_all(&sh).unwrap();
    fs::create_dir_all(&go).unwrap();
    fs::write(sh.join("forge.build.toml"), SHELL).unwrap();
    fs::write(sh.join("msg.txt"), "hello remote\n").unwrap();
    fs::write(sh.join("tool.sh"), "#!/bin/sh\necho tool ran\n").unwrap();
    let mut perm = fs::metadata(sh.join("tool.sh")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
    fs::set_permissions(sh.join("tool.sh"), perm).unwrap();
    let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/demo/api");
    for f in ["forge.build.toml", "go.mod", "main.go"] {
        fs::copy(demo.join(f), go.join(f)).unwrap();
    }
    (sh, go)
}

#[test]
fn shared_cache_and_remote_exec() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("forge-e2e-remote-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let tok = tmp.join("token");
    fs::write(&tok, format!("{TOKEN}\n")).unwrap();
    let go = Command::new("go").arg("version").output().is_ok_and(|o| o.status.success());
    if !go {
        eprintln!("go not installed: skipping the Go project");
    }

    // 1-2. A cache server; the first build runs everything and uploads it.
    let cache = serve(&tmp.join("cache-srv"), &tok, &[]);
    let (sh, gop) = projects(&tmp.join("p1"));
    let rc = ["--remote-cache", cache.1.as_str()];
    let (out, _) = build(&sh, &tmp.join("d1"), &rc, Some(TOKEN));
    assert!(out.contains("3 steps: 3 built, 0 cached"), "{out}");
    if go {
        let (out, _) = build(&gop, &tmp.join("d1"), &rc, Some(TOKEN));
        assert!(out.contains("1 steps: 1 built, 0 cached"), "{out}");
    }

    // 3. A fresh machine: empty local cache, no outputs. Everything comes from the server.
    let (sh2, go2) = projects(&tmp.join("p2"));
    let (out, _) = build(&sh2, &tmp.join("d2"), &rc, Some(TOKEN));
    assert!(out.contains("3 steps: 0 built, 3 cached") && out.matches(" remote ").count() == 3, "{out}");
    assert_eq!(fs::read(sh2.join("used.txt")).unwrap(), b"tool ran\nHELLO REMOTE\n");
    if go {
        let (out, _) = build(&go2, &tmp.join("d2"), &rc, Some(TOKEN));
        assert!(out.contains("1 steps: 0 built, 1 cached"), "{out}");
        assert_eq!(fs::read(go2.join("rootfs/api")).unwrap(), fs::read(gop.join("rootfs/api")).unwrap());
    }

    // Without the token the server answers 401: one warning, then a local build.
    let (out, err) = build(&projects(&tmp.join("p3")).0, &tmp.join("d3"), &rc, None);
    assert!(out.contains("3 steps: 3 built") && err.matches("warning").count() == 1 && err.contains("401"), "{out}{err}");

    // 4. Remote execution on a fresh worker from a fresh local cache: every step runs there.
    let worker_dir = tmp.join("worker-srv");
    let worker = serve(&worker_dir, &tok, &["--exec"]);
    let (sh4, go4) = projects(&tmp.join("p4"));
    let rx = ["--remote-exec", worker.1.as_str()];
    let (out, err) = build(&sh4, &tmp.join("d4"), &rx, Some(TOKEN));
    assert!(out.contains("3 steps: 0 built, 3 remote-exec, 0 cached"), "{out}{err}");
    let ran_in = fs::read_to_string(sh4.join("where.txt")).unwrap();
    assert!(ran_in.starts_with(worker_dir.join("exec").to_str().unwrap()), "{ran_in}");
    for f in ["gen/upper.txt", "gen/tool.sh", "used.txt"] {
        assert_eq!(fs::read(sh4.join(f)).unwrap(), fs::read(sh.join(f)).unwrap(), "{f}");
    }
    assert_eq!(fs::read_link(sh4.join("gen/link")).unwrap(), Path::new("upper.txt"));
    assert_eq!(fs::metadata(sh4.join("gen/tool.sh")).unwrap().permissions(), fs::metadata(sh.join("gen/tool.sh")).unwrap().permissions());
    assert!(sh2.join("gen/empty").is_dir() && sh4.join("gen/empty").is_dir());
    assert_eq!(fs::metadata(sh2.join("gen/upper.txt")).unwrap().permissions(), fs::metadata(sh.join("gen/upper.txt")).unwrap().permissions());
    if go {
        let (out, err) = build(&go4, &tmp.join("d4"), &rx, Some(TOKEN));
        assert!(out.contains("1 steps: 0 built, 1 remote-exec, 0 cached"), "{out}{err}");
        assert_eq!(fs::read(go4.join("rootfs/api")).unwrap(), fs::read(gop.join("rootfs/api")).unwrap(), "same bytes as the local build");
    }
    assert_eq!(fs::read_dir(worker_dir.join("exec")).unwrap().count(), 0, "worker cleaned its work dirs");

    // An edit during a remote step doesn't reach the worker; the next build has it.
    let slow = tmp.join("p6");
    fs::create_dir_all(&slow).unwrap();
    fs::write(slow.join("forge.build.toml"), "[build.a]\ncmd = \"sleep 1; cat in > out\"\ninputs = [\"in\"]\noutputs = [\"out\"]\n").unwrap();
    fs::write(slow.join("in"), "old").unwrap();
    let out = std::thread::scope(|s| {
        let b = s.spawn(|| build(&slow, &tmp.join("d6"), &rx, Some(TOKEN)));
        while fs::read_dir(worker_dir.join("exec")).unwrap().next().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        fs::write(slow.join("in"), "new").unwrap();
        b.join().unwrap().0
    });
    assert!(out.contains("1 remote-exec"), "{out}");
    assert_eq!(fs::read(slow.join("out")).unwrap(), b"old");
    let (out, _) = build(&slow, &tmp.join("d6"), &rx, Some(TOKEN));
    assert!(out.contains("1 remote-exec"), "{out}");
    assert_eq!(fs::read(slow.join("out")).unwrap(), b"new");

    // 5. Unreachable worker: one warning, then a local build.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let (out, err) = build(&projects(&tmp.join("p5")).0, &tmp.join("d5"), &["--remote-exec", &format!("http://{dead}")], Some(TOKEN));
    assert!(out.contains("3 steps: 3 built, 0 remote-exec, 0 cached") && err.matches("warning").count() == 1, "{out}{err}");

    drop((cache, worker));
    let _ = fs::remove_dir_all(&tmp);
}
