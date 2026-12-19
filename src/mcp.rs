//! `forge mcp`: a Model Context Protocol server over stdio (JSON-RPC 2.0, one message per line).
//! Every tool runs this same binary with an argv (never a shell), so tools can only do what forge's
//! own commands do. Paths they are given must be below the directory the server was started in, unless the user
//! allowed others; what a project's own files say (build commands, volumes in forge.toml) isn't limited. stdout carries protocol messages only; logs go to stderr.

use crate::build::TOKEN_URL;
use crate::config::Config;
use crate::orch::{MAX_OUTPUT, cut, logs, spawn_up, tail};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::io::{BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// `--allow-host-paths`
static HOST_PATHS: OnceLock<bool> = OnceLock::new();

type Args = Map<String, Value>;

/// Text for the client, and whether the tool failed.
type Reply = (String, bool);

struct Tool {
    name: &'static str,
    description: &'static str,
    /// JSON Schema of the arguments.
    schema: &'static str,
    call: fn(&Args) -> Result<Reply>,
}

const FILE: &str = r#""file": {"type": "string", "description": "Path to the services file (default forge.toml in the server's working directory)."}"#;

// New commands (push, k8s render/deploy/status, cache serve, cluster, cri) go here: one entry each,
// usually `call: |a| run(&[...argv from a...], timeout(a, N)?)`.
static TOOLS: &[Tool] = &[
    Tool {
        name: "forge_run",
        description: "Run a one-shot command in a rootless container and return its output and exit code. It can change host files: everything in \
                      the host directories given as volumes, and in a rootfs directory given as image. For commands that finish \
                      (tests, scripts, `echo`); not for servers or long-running services: use forge_up for those. \
                      Pulls the image first if it is not cached.",
        schema: r#"{"type": "object", "required": ["image", "cmd"], "additionalProperties": false, "properties": {
            "image": {"type": "string", "description": "OCI image reference such as alpine or ghcr.io/org/app:tag, or an absolute path to a rootfs directory, below the server's working directory."},
            "cmd": {"type": "array", "items": {"type": "string"}, "description": "Command and arguments; replaces the image's CMD (ENTRYPOINT is kept). Empty = image default."},
            "env": {"type": "object", "additionalProperties": {"type": "string"}, "description": "Environment variables."},
            "volumes": {"type": "array", "items": {"type": "string"}, "description": "Bind mounts, /abs/host/path:/container/path[:ro]. The container can change the host files unless :ro. The host path must be below the server's working directory, unless the user started forge mcp with --allow-host-paths."},
            "ports": {"type": "array", "items": {"type": "string"}, "description": "Published ports, [ip:]host_port:container_port, with /udp at the end for UDP."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds before the container is killed (default 60)."}}}"#,
        call: run_tool,
    },
    Tool {
        name: "forge_pull",
        description: "Download or refresh an OCI image into forge's local cache.",
        schema: r#"{"type": "object", "required": ["image"], "additionalProperties": false, "properties": {
            "image": {"type": "string", "description": "Image reference, e.g. redis:alpine."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds (default 600)."}}}"#,
        call: |a| run(&["pull".into(), word(a, "image")?], timeout(a, 600)?),
    },
    Tool {
        name: "forge_build",
        description: "Incrementally build a project directory (steps from its forge.build.toml, else its Dockerfile, else detected Cargo/npm/Python/Go). \
                      Steps run on the host, not in a container, with all the user's rights: build only projects the user trusts. A Dockerfile's run in containers and \
                      give a local image, named on the last line. Unchanged steps are cache hits.",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "dir": {"type": "string", "description": "Project directory, in the server's working directory (default)."},
            "jobs": {"type": "integer", "minimum": 1, "maximum": 1024, "description": "Steps to run at once (default: CPU count)."},
            "target": {"type": "string", "description": "Dockerfile only: build this stage (its AS name or number from 0), not the last."},
            "remote_cache": {"type": "string", "description": "Shared HTTP cache URL (bazel-remote layout), e.g. http://cache:8080. Gets FORGE_REMOTE_TOKEN only if the user set FORGE_REMOTE_TOKEN_URL to this URL."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds (default 1800)."}}}"#,
        call: build_tool,
    },
    Tool {
        name: "forge_up",
        description: "Start the services of a forge.toml in the background (`forge up`), wait until every replica is healthy, \
                      one keeps crashing or the timeout passes, and return `forge ps` plus the log tail. The file's volumes can give services \
                      any host path, and its builds can run commands on the host. The project keeps running after this \
                      returns; stop it with forge_down. Read later logs with forge_logs.",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "file": {"type": "string", "description": "Path to the services file (default forge.toml in the server's working directory)."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds to wait for health (default 120)."}}}"#,
        call: up_tool,
    },
    Tool {
        name: "forge_ps",
        description: "Show the replicas of a project started with forge up: service, wanted count, pid, health, spec, ports.",
        schema: "",
        call: |a| run(&["ps".into(), file_flag(a)?], timeout(a, 10)?),
    },
    Tool {
        name: "forge_down",
        description: "Stop a project started with forge up. With volumes=true it also DELETES the project's named volumes: \
                      their data is destroyed for good. Only set it when the user asked to remove the data.",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "file": {"type": "string", "description": "Path to the services file (default forge.toml in the server's working directory)."},
            "volumes": {"type": "boolean", "description": "Also delete named volumes (destroys data). Default false."}}}"#,
        call: |a| {
            let mut argv = vec!["down".into(), file_flag(a)?];
            if flag(a, "volumes")? {
                argv.push("--volumes".into());
            }
            run(&argv, Duration::from_secs(90))
        },
    },
    Tool {
        name: "forge_logs",
        description: "Tail of the merged log of a project started by forge_up or `forge up -d` (not of one running in a terminal).",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "file": {"type": "string", "description": "Path to the services file (default forge.toml in the server's working directory)."},
            "lines": {"type": "integer", "minimum": 1, "maximum": 5000, "description": "Lines to return (default 100)."}}}"#,
        call: logs_tool,
    },
    Tool {
        name: "forge_exec",
        description: "Run a command inside a service container started by `forge dev` (not `forge up`). The command runs in \
                      the container's namespaces and root, never on the host.",
        schema: r#"{"type": "object", "required": ["service", "cmd"], "additionalProperties": false, "properties": {
            "service": {"type": "string", "description": "Service name from forge.toml."},
            "cmd": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": "Command and arguments."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds (default 60)."}}}"#,
        call: |a| {
            let cmd = strings(a, "cmd")?;
            if cmd.is_empty() {
                bail!("cmd: give a command");
            }
            let argv: Vec<String> = ["exec".into(), word(a, "service")?, "--".into()].into_iter().chain(cmd).collect();
            run(&argv, timeout(a, 60)?)
        },
    },
    Tool {
        name: "forge_validate_config",
        description: "Check a forge.toml without running anything: reports parse/validation errors, or the service start order.",
        schema: "",
        call: |a| {
            let cfg = Config::load(&file(a)?)?;
            Ok((format!("ok: {} services; start order: {}", cfg.services.len(), cfg.start_order()?.join(", ")), false))
        },
    },
];

/// The schema of tools whose only argument is `file`.
fn schema(t: &Tool) -> Value {
    let s = if t.schema.is_empty() { format!(r#"{{"type": "object", "additionalProperties": false, "properties": {{{FILE}}}}}"#) } else { t.schema.into() };
    serde_json::from_str(&s).expect("tool schemas are valid JSON")
}

pub fn serve(allow_host_paths: bool) -> Result<()> {
    let _ = HOST_PATHS.set(allow_host_paths);
    if std::env::var_os(TOKEN_URL).is_none() {
        unsafe { std::env::set_var(TOKEN_URL, "") }; // no other thread yet; every tool's forge inherits it
    }
    eprintln!("forge mcp: serving on stdio");
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp) = handle(&line) {
            // shortcut: one request at a time, no cancellation or progress; a long forge_up blocks the next request.
            writeln!(out, "{resp}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// One incoming line -> the response line, if it needs one.
fn handle(line: &str) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
    };
    let id = msg.get("id").cloned();
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // A response to us (we send no requests) or garbage.
        return id.filter(|_| msg.get("result").is_none() && msg.get("error").is_none()).map(|id| error(id, -32600, "invalid request"));
    };
    let id = id?; // notifications (initialized, cancelled, ...) need no answer
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "forge", "version": env!("CARGO_PKG_VERSION")},
            })
        }
        "ping" => json!({}),
        "tools/list" => {
            let tools: Vec<Value> = TOOLS.iter().map(|t| json!({"name": t.name, "description": t.description, "inputSchema": schema(t)})).collect();
            json!({"tools": tools})
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let Some(tool) = TOOLS.iter().find(|t| t.name == name) else {
                return Some(error(id, -32602, &format!("unknown tool {name:?}")));
            };
            let args = match &params["arguments"] {
                Value::Null => Map::new(),
                Value::Object(m) => m.clone(),
                _ => return Some(error(id, -32602, "arguments must be an object")),
            };
            eprintln!("forge mcp: {name}");
            let (text, is_error) = (tool.call)(&args).unwrap_or_else(|e| (format!("{e:#}"), true));
            json!({"content": [{"type": "text", "text": text}], "isError": is_error})
        }
        _ => return Some(error(id, -32601, &format!("method not found: {method}"))),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

// --- arguments, validated here so nothing reaches forge's argv as a flag by accident ---

fn strings(a: &Args, key: &str) -> Result<Vec<String>> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(v)) => v.iter().map(|s| s.as_str().map(String::from).with_context(|| format!("{key}: want strings"))).collect(),
        _ => bail!("{key}: want an array of strings"),
    }
}

fn opt_str<'a>(a: &'a Args, key: &str) -> Result<Option<&'a str>> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        _ => bail!("{key}: want a string"),
    }
}

/// A required positional argument: non-empty and not flag-like.
fn word(a: &Args, key: &str) -> Result<String> {
    let s = opt_str(a, key)?.with_context(|| format!("{key} is required"))?;
    if s.is_empty() || s.starts_with('-') || s.chars().any(char::is_control) {
        bail!("{key}: {s:?} is not a valid value");
    }
    Ok(s.into())
}

fn flag(a: &Args, key: &str) -> Result<bool> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        _ => bail!("{key}: want true or false"),
    }
}

fn int(a: &Args, key: &str, max: u64) -> Result<Option<u64>> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(v.as_u64().filter(|n| (1..=max).contains(n)).with_context(|| format!("{key}: want an integer 1..={max}"))?)),
    }
}

fn timeout(a: &Args, default: u64) -> Result<Duration> {
    Ok(Duration::from_secs(int(a, "timeout", 3600)?.unwrap_or(default)))
}

/// `path` without links and `..`, if tools may use it.
// shortcut: checked before forge opens it, so what already runs in that directory could swap it meanwhile; pass an open directory on if such a container must be kept in too.
fn allowed(path: &Path) -> Result<PathBuf> {
    let real = fs::canonicalize(path).with_context(|| path.display().to_string())?;
    let base = fs::canonicalize(".")?;
    if !real.starts_with(&base) && !HOST_PATHS.get().is_some_and(|a| *a) {
        bail!("{} is outside {}, the directory this server was started in; only the user can allow that, by starting it as `forge mcp --allow-host-paths`", real.display(), base.display());
    }
    Ok(real)
}

/// The services file, made absolute: it must exist.
fn file(a: &Args) -> Result<PathBuf> {
    allowed(Path::new(opt_str(a, "file")?.unwrap_or("forge.toml"))).context("services file")
}

fn file_flag(a: &Args) -> Result<String> {
    Ok(format!("--file={}", file(a)?.display()))
}

fn run_tool(a: &Args) -> Result<Reply> {
    let mut argv = vec!["run".into()];
    for (k, v) in a.get("env").and_then(Value::as_object).into_iter().flatten() {
        let v = v.as_str().with_context(|| format!("env {k}: want a string"))?;
        if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
            bail!("env: bad variable {k:?}");
        }
        argv.push(format!("--env={k}={v}"));
    }
    for v in strings(a, "volumes")? {
        if !v.starts_with('/') {
            bail!("volume {v:?}: host path must be absolute");
        }
        let v = crate::parse_volume(&v)?;
        argv.push(format!("--volume={}:{}{}", allowed(&v.host).context("volume")?.display(), v.ctr, if v.ro { ":ro" } else { "" }));
    }
    argv.extend(strings(a, "ports")?.into_iter().map(|p| format!("--publish={p}")));
    let image = word(a, "image")?;
    let path = Path::new(&image);
    argv.push(if image.starts_with(['/', '.']) || path.is_dir() { allowed(path).context("image")?.display().to_string() } else { image });
    argv.push("--".into());
    argv.extend(strings(a, "cmd")?);
    run(&argv, timeout(a, 60)?)
}

fn build_tool(a: &Args) -> Result<Reply> {
    let dir = opt_str(a, "dir")?.unwrap_or(".");
    let dir = allowed(Path::new(dir)).context("dir")?;
    if !dir.is_dir() {
        bail!("dir {}: not a directory", dir.display());
    }
    let mut argv = vec!["build".into(), dir.display().to_string()];
    if let Some(j) = int(a, "jobs", 1024)? {
        argv.push(format!("--jobs={j}"));
    }
    if let Some(url) = opt_str(a, "remote_cache")? {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("remote_cache: want an http:// or https:// URL");
        }
        argv.push(format!("--remote-cache={url}"));
    }
    if let Some(stage) = opt_str(a, "target")? {
        argv.push(format!("--target={stage}"));
    }
    run(&argv, timeout(a, 1800)?)
}

fn up_tool(a: &Args) -> Result<Reply> {
    let file = file(a)?;
    let cfg = Config::load(&file)?;
    let wait = timeout(a, 120)?;
    let (mut child, log) = spawn_up(&file)?;
    let (tx, exited) = mpsc::channel();
    thread::spawn(move || drop(tx.send(child.wait()))); // reaps it whenever it exits
    let deadline = Instant::now() + wait;
    loop {
        if let Ok(status) = exited.try_recv() {
            return Ok((format!("forge up exited ({})\n{}", status.map(|s| s.to_string()).unwrap_or_default(), tail(&log, 50)?), true));
        }
        let (_, ps) = forge(&["ps".into(), format!("--file={}", file.display())], Duration::from_secs(10))?;
        let ready = ready(&cfg, &ps);
        let looping = ps.contains(": crash loop: ");
        if ready || looping || Instant::now() > deadline {
            let note = if ready {
                ""
            } else if looping {
                "\na service keeps failing to run; forge keeps retrying it. Fix its command, volumes or env in forge.toml: saving the file restarts it"
            } else { "\nnot all replicas healthy yet; the project is still running (forge_down stops it)" };
            return Ok((format!("{ps}{note}\n--- log tail ---\n{}", tail(&log, 30)?), !ready));
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// Does `forge ps` output show a live controller and every wanted replica healthy on the current spec?
fn ready(cfg: &Config, ps: &str) -> bool {
    if !ps.lines().next().is_some_and(|l| l.ends_with(')') && l.contains(" running (")) {
        return false;
    }
    let rows: Vec<Vec<&str>> = ps.lines().skip(2).filter(|l| !l.contains("(old)")).map(|l| l.split_whitespace().collect()).collect();
    cfg.services.iter().all(|(name, s)| rows.iter().filter(|r| r.len() > 4 && r[0] == name && r[4] == "healthy").count() >= s.replicas as usize)
}

fn logs_tool(a: &Args) -> Result<Reply> {
    Ok((logs(&file(a)?, None, int(a, "lines", 5000)?.unwrap_or(100) as usize)?, false))
}

/// Run forge and turn its exit code and output into a reply.
fn run(argv: &[String], timeout: Duration) -> Result<Reply> {
    let (code, out) = forge(argv, timeout)?;
    Ok(match code {
        Some(c) => (format!("{out}\n[exit code {c}]"), c != 0),
        None => (format!("{out}\n[killed: still running after {}s]", timeout.as_secs()), true),
    })
}

/// This binary with `argv`, stdout and stderr interleaved; exit code (128+signal if killed), None on timeout.
fn forge(argv: &[String], timeout: Duration) -> Result<(Option<i32>, String)> {
    let (mut r, w) = std::io::pipe()?;
    let mut child = Command::new(crate::exe())
        .args(argv)
        .stdin(Stdio::null()) // our stdin is the protocol stream
        .stdout(w.try_clone()?)
        .stderr(w)
        .process_group(0) // so a timeout kills the container too
        .spawn()?;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done) = mpsc::channel();
    let sink = buf.clone();
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n @ 1..) = r.read(&mut chunk) {
            let mut b = sink.lock().unwrap();
            b.extend_from_slice(&chunk[..n]);
            if b.len() > 2 * MAX_OUTPUT {
                let over = b.len() - MAX_OUTPUT;
                b.drain(..over);
            }
        }
        let _ = done_tx.send(());
    });
    let deadline = Instant::now() + timeout;
    let pg = -(child.id() as i32);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if Instant::now() > deadline {
            unsafe { libc::kill(pg, libc::SIGTERM) };
            let grace = Instant::now() + Duration::from_secs(5);
            while child.try_wait()?.is_none() && Instant::now() < grace {
                thread::sleep(Duration::from_millis(50));
            }
            unsafe { libc::kill(pg, libc::SIGKILL) };
            child.wait()?;
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    // Something the command left behind may hold the pipe open; don't wait for it long.
    let _ = done.recv_timeout(Duration::from_secs(2));
    let out = cut(&buf.lock().unwrap(), 0);
    use std::os::unix::process::ExitStatusExt;
    Ok((status.map(|s| s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0))), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(msg: Value) -> Value {
        handle(&msg.to_string()).expect("a response")
    }

    #[test]
    fn initializes() {
        let r = call(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}));
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(r["result"]["serverInfo"]["name"], "forge");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        let r = call(json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}}));
        assert_eq!(r["result"]["protocolVersion"], VERSIONS[0]);
        assert!(handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert_eq!(call(json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}))["result"], json!({}));
    }

    #[test]
    fn lists_tools_with_schemas() {
        let r = call(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        for t in tools {
            let s = &t["inputSchema"];
            assert_eq!(s["type"], "object", "{}", t["name"]);
            assert!(s["properties"].is_object() && t["description"].as_str().unwrap().len() > 20);
            for req in s["required"].as_array().into_iter().flatten() {
                assert!(s["properties"][req.as_str().unwrap()].is_object(), "{} requires an unknown property", t["name"]);
            }
        }
        assert!(tools.iter().any(|t| t["name"] == "forge_validate_config"));
    }

    #[test]
    fn rejects_bad_messages() {
        assert_eq!(call(json!({"jsonrpc": "2.0", "id": 1, "method": "nope"}))["error"]["code"], -32601);
        assert_eq!(handle("{not json").unwrap()["error"]["code"], -32700);
        assert_eq!(call(json!({"jsonrpc": "2.0", "id": 1}))["error"]["code"], -32600);
        let r = call(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "rm_rf"}}));
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn bad_arguments_are_tool_errors() {
        let call_tool = |name: &str, args: Value| call(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}))["result"].clone();
        for (name, args) in [
            ("forge_run", json!({"image": "--privileged", "cmd": ["sh"]})),
            ("forge_run", json!({"cmd": ["sh"]})),
            ("forge_run", json!({"image": "alpine", "volumes": ["rel/dir:/x"]})),
            ("forge_run", json!({"image": "alpine", "env": {"A=B": "c"}})),
            ("forge_exec", json!({"service": "web", "cmd": []})),
            ("forge_build", json!({"remote_cache": "file:///etc"})),
            ("forge_down", json!({"file": "/no/such/forge.toml"})),
            ("forge_pull", json!({"image": "alpine", "timeout": 0})),
        ] {
            let r = call_tool(name, args.clone());
            assert_eq!(r["isError"], true, "{name} {args}");
        }
    }

    #[test]
    fn reads_readiness_from_ps() {
        let cfg = Config::parse("[services.cache]\nimage='r'\n[services.api]\nimage='a'\nreplicas=2\n").unwrap();
        let head = "project demo: controller pid 42 running (/x/forge.toml)\nSERVICE WANT REPLICA PID STATE SPEC PORTS\n";
        let ps = |rows: &str| format!("{head}{rows}");
        let cache = "cache 1 cache-1 10 healthy abc\n";
        let api = |n, s| format!("api 2 api-{n} 1{n} {s} def 127.0.0.1:1\n");
        assert!(ready(&cfg, &ps(&format!("{cache}{}{}", api(1, "healthy"), api(2, "healthy")))));
        assert!(!ready(&cfg, &ps(&format!("{cache}{}{}", api(1, "healthy"), api(2, "starting")))));
        assert!(!ready(&cfg, &ps(&format!("{cache}{}", api(1, "healthy")))));
        assert!(!ready(&cfg, &ps(&format!("{cache}{}api 2 api-3 13 healthy old (old)\n", api(1, "healthy")))));
        assert!(!ready(&cfg, "project demo: not running\n"));
        assert!(!ready(&cfg, &ps(&format!("{cache}{}{}", api(1, "healthy"), api(2, "healthy"))).replace("running", "gone")));
    }
}
