//! `fastcon mcp`: a Model Context Protocol server over stdio (JSON-RPC 2.0, one message per line).
//! Every tool runs this same binary with an argv (never a shell), so tools can only do what fastcon's
//! own commands do. stdout carries protocol messages only; logs go to stderr.

use crate::config::Config;
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::io::{BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

/// Tool output is cut to its last this-many bytes.
const MAX_OUTPUT: usize = 16 * 1024;
const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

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

const FILE: &str = r#""file": {"type": "string", "description": "Path to the services file (default fastcon.toml in the server's working directory)."}"#;

// New commands (push, k8s render/deploy/status, cache serve, cluster, cri) go here: one entry each,
// usually `call: |a| run(&[...argv from a...], timeout(a, N)?)`.
static TOOLS: &[Tool] = &[
    Tool {
        name: "fastcon_run",
        description: "Run a one-shot command in a rootless container and return its output and exit code. For commands that finish \
                      (tests, scripts, `echo`); not for servers or long-running services: use fastcon_up for those. \
                      Pulls the image first if it is not cached.",
        schema: r#"{"type": "object", "required": ["image", "cmd"], "additionalProperties": false, "properties": {
            "image": {"type": "string", "description": "OCI image reference such as alpine or ghcr.io/org/app:tag, or an absolute path to a rootfs directory."},
            "cmd": {"type": "array", "items": {"type": "string"}, "description": "Command and arguments; replaces the image's CMD (ENTRYPOINT is kept). Empty = image default."},
            "env": {"type": "object", "additionalProperties": {"type": "string"}, "description": "Environment variables."},
            "volumes": {"type": "array", "items": {"type": "string"}, "description": "Bind mounts, /abs/host/path:/container/path[:ro]."},
            "ports": {"type": "array", "items": {"type": "string"}, "description": "Published TCP ports, [ip:]host_port:container_port."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds before the container is killed (default 60)."}}}"#,
        call: run_tool,
    },
    Tool {
        name: "fastcon_pull",
        description: "Download or refresh an OCI image into fastcon's local cache.",
        schema: r#"{"type": "object", "required": ["image"], "additionalProperties": false, "properties": {
            "image": {"type": "string", "description": "Image reference, e.g. redis:alpine."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds (default 600)."}}}"#,
        call: |a| run(&["pull".into(), word(a, "image")?], timeout(a, 600)?),
    },
    Tool {
        name: "fastcon_build",
        description: "Incrementally build a project directory (steps from its fastcon.build.toml, or detected Cargo/npm/Python/Go). \
                      Build steps run on the host, as the project's own build commands do. Unchanged steps are cache hits.",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "dir": {"type": "string", "description": "Project directory (default: the server's working directory)."},
            "jobs": {"type": "integer", "minimum": 1, "maximum": 1024, "description": "Steps to run at once (default: CPU count)."},
            "remote_cache": {"type": "string", "description": "Shared HTTP cache URL (bazel-remote layout), e.g. http://cache:8080."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds (default 1800)."}}}"#,
        call: build_tool,
    },
    Tool {
        name: "fastcon_up",
        description: "Start the services of a fastcon.toml in the background (`fastcon up`), wait until every replica is healthy \
                      or the timeout passes, and return `fastcon ps` plus the log tail. The project keeps running after this \
                      returns; stop it with fastcon_down. Read later logs with fastcon_logs.",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "file": {"type": "string", "description": "Path to the services file (default fastcon.toml in the server's working directory)."},
            "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "Seconds to wait for health (default 120)."}}}"#,
        call: up_tool,
    },
    Tool {
        name: "fastcon_ps",
        description: "Show the replicas of a project started with fastcon up: service, wanted count, pid, health, spec, ports.",
        schema: "",
        call: |a| run(&["ps".into(), file_flag(a)?], timeout(a, 10)?),
    },
    Tool {
        name: "fastcon_down",
        description: "Stop a project started with fastcon up. With volumes=true it also DELETES the project's named volumes: \
                      their data is destroyed for good. Only set it when the user asked to remove the data.",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "file": {"type": "string", "description": "Path to the services file (default fastcon.toml in the server's working directory)."},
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
        name: "fastcon_logs",
        description: "Tail of the merged log of a project started by fastcon_up (not of one started by hand in a terminal).",
        schema: r#"{"type": "object", "additionalProperties": false, "properties": {
            "file": {"type": "string", "description": "Path to the services file (default fastcon.toml in the server's working directory)."},
            "lines": {"type": "integer", "minimum": 1, "maximum": 5000, "description": "Lines to return (default 100)."}}}"#,
        call: logs_tool,
    },
    Tool {
        name: "fastcon_exec",
        description: "Run a command inside a service container started by `fastcon dev` (not `fastcon up`). The command runs in \
                      the container's namespaces and root, never on the host.",
        schema: r#"{"type": "object", "required": ["service", "cmd"], "additionalProperties": false, "properties": {
            "service": {"type": "string", "description": "Service name from fastcon.toml."},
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
        name: "fastcon_validate_config",
        description: "Check a fastcon.toml without running anything: reports parse/validation errors, or the service start order.",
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

pub fn serve() -> Result<()> {
    eprintln!("fastcon mcp: serving on stdio");
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(resp) = handle(&line) {
            // shortcut: one request at a time, no cancellation or progress; a long fastcon_up blocks the next request.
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
                "serverInfo": {"name": "fastcon", "version": env!("CARGO_PKG_VERSION")},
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
            eprintln!("fastcon mcp: {name}");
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

// --- arguments, validated here so nothing reaches fastcon's argv as a flag by accident ---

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

/// The services file, made absolute: it must exist.
fn file(a: &Args) -> Result<PathBuf> {
    let f = opt_str(a, "file")?.unwrap_or("fastcon.toml");
    fs::canonicalize(f).with_context(|| format!("services file {f}"))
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
        argv.push(format!("--volume={v}"));
    }
    argv.extend(strings(a, "ports")?.into_iter().map(|p| format!("--publish={p}")));
    argv.push(word(a, "image")?);
    argv.push("--".into());
    argv.extend(strings(a, "cmd")?);
    run(&argv, timeout(a, 60)?)
}

fn build_tool(a: &Args) -> Result<Reply> {
    let dir = opt_str(a, "dir")?.unwrap_or(".");
    let dir = fs::canonicalize(dir).with_context(|| format!("dir {dir}"))?;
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
    run(&argv, timeout(a, 1800)?)
}

/// Where fastcon_up sends the controller's output; `fastcon down` removes it with the project state.
fn log_path(file: &Path) -> Result<PathBuf> {
    let (_, project) = crate::orch::project(file)?;
    Ok(crate::orch::state_dir(&project).join("mcp-up.log"))
}

fn up_tool(a: &Args) -> Result<Reply> {
    let file = file(a)?;
    let cfg = Config::load(&file)?;
    let wait = timeout(a, 120)?;
    let log = log_path(&file)?;
    fs::create_dir_all(log.parent().unwrap())?;
    // Append: if this project is already up, its log stays and `up` adds why it refused.
    let out = fs::OpenOptions::new().create(true).append(true).open(&log)?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("up")
        .arg(format!("--file={}", file.display()))
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .process_group(0) // outlives this request, and a Ctrl-C meant for the client does not reach it
        .spawn()?;
    let (tx, exited) = mpsc::channel();
    thread::spawn(move || drop(tx.send(child.wait()))); // reaps it whenever it exits
    let deadline = Instant::now() + wait;
    loop {
        if let Ok(status) = exited.try_recv() {
            return Ok((format!("fastcon up exited ({})\n{}", status.map(|s| s.to_string()).unwrap_or_default(), tail(&log, 50)), true));
        }
        let (_, ps) = fastcon(&["ps".into(), format!("--file={}", file.display())], Duration::from_secs(10))?;
        let ready = ready(&cfg, &ps);
        if ready || Instant::now() > deadline {
            let note = if ready { "" } else { "\nnot all replicas healthy yet; the project is still running (fastcon_down stops it)" };
            return Ok((format!("{ps}{note}\n--- log tail ---\n{}", tail(&log, 30)), !ready));
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// Does `fastcon ps` output show a live controller and every wanted replica healthy on the current spec?
fn ready(cfg: &Config, ps: &str) -> bool {
    if !ps.lines().next().is_some_and(|l| l.ends_with(')') && l.contains(" running (")) {
        return false;
    }
    let rows: Vec<Vec<&str>> = ps.lines().skip(2).filter(|l| !l.contains("(old)")).map(|l| l.split_whitespace().collect()).collect();
    cfg.services.iter().all(|(name, s)| rows.iter().filter(|r| r.len() > 4 && r[0] == name && r[4] == "healthy").count() >= s.replicas as usize)
}

fn logs_tool(a: &Args) -> Result<Reply> {
    let log = log_path(&file(a)?)?;
    if !log.exists() {
        bail!("no log at {}: start the project with fastcon_up first", log.display());
    }
    Ok((tail(&log, int(a, "lines", 5000)?.unwrap_or(100) as usize), false))
}

/// Last `lines` lines of a file, capped at MAX_OUTPUT bytes.
fn tail(path: &Path, lines: usize) -> String {
    // shortcut: reads the whole log; fine while logs are small, seek from the end when they are not.
    let bytes = fs::read(path).unwrap_or_default();
    let start = bytes.iter().enumerate().rev().filter(|(_, b)| **b == b'\n').nth(lines).map_or(0, |(i, _)| i + 1);
    cut(&bytes[start..])
}

fn cut(b: &[u8]) -> String {
    match b.len().checked_sub(MAX_OUTPUT) {
        Some(over) if over > 0 => format!("[{over} bytes cut]\n{}", String::from_utf8_lossy(&b[over..])),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Run fastcon and turn its exit code and output into a reply.
fn run(argv: &[String], timeout: Duration) -> Result<Reply> {
    let (code, out) = fastcon(argv, timeout)?;
    Ok(match code {
        Some(c) => (format!("{out}\n[exit code {c}]"), c != 0),
        None => (format!("{out}\n[killed: still running after {}s]", timeout.as_secs()), true),
    })
}

/// This binary with `argv`, stdout and stderr interleaved; exit code (128+signal if killed), None on timeout.
fn fastcon(argv: &[String], timeout: Duration) -> Result<(Option<i32>, String)> {
    let (mut r, w) = std::io::pipe()?;
    let mut child = Command::new(std::env::current_exe()?)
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
    let out = cut(&buf.lock().unwrap());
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
        assert_eq!(r["result"]["serverInfo"]["name"], "fastcon");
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
        assert!(tools.iter().any(|t| t["name"] == "fastcon_validate_config"));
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
            ("fastcon_run", json!({"image": "--privileged", "cmd": ["sh"]})),
            ("fastcon_run", json!({"cmd": ["sh"]})),
            ("fastcon_run", json!({"image": "alpine", "volumes": ["rel/dir:/x"]})),
            ("fastcon_run", json!({"image": "alpine", "env": {"A=B": "c"}})),
            ("fastcon_exec", json!({"service": "web", "cmd": []})),
            ("fastcon_build", json!({"remote_cache": "file:///etc"})),
            ("fastcon_down", json!({"file": "/no/such/fastcon.toml"})),
            ("fastcon_pull", json!({"image": "alpine", "timeout": 0})),
        ] {
            let r = call_tool(name, args.clone());
            assert_eq!(r["isError"], true, "{name} {args}");
        }
        let dir = std::env::temp_dir().join(format!("fastcon-mcp-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("fastcon.toml");
        fs::write(&f, "[services.a]\nimage='x'\ndepends_on=['b']\n[services.b]\nimage='y'\n").unwrap();
        let r = call_tool("fastcon_validate_config", json!({"file": f}));
        assert_eq!((r["isError"].clone(), r["content"][0]["text"].clone()), (json!(false), json!("ok: 2 services; start order: b, a")));
        fs::write(&f, "[services.a]\n").unwrap();
        assert_eq!(call_tool("fastcon_validate_config", json!({"file": f}))["isError"], true);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reads_readiness_from_ps() {
        let cfg = Config::parse("[services.cache]\nimage='r'\n[services.api]\nimage='a'\nreplicas=2\n").unwrap();
        let head = "project demo: controller pid 42 running (/x/fastcon.toml)\nSERVICE WANT REPLICA PID STATE SPEC PORTS\n";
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

    #[test]
    fn tails_and_cuts() {
        let dir = std::env::temp_dir().join(format!("fastcon-mcp-tail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("log");
        fs::write(&f, "a\nb\nc\n").unwrap();
        assert_eq!(tail(&f, 2), "b\nc\n");
        assert_eq!(tail(&f, 9), "a\nb\nc\n");
        let big = vec![b'x'; MAX_OUTPUT + 5];
        assert!(cut(&big).starts_with("[5 bytes cut]\n") && cut(&big).len() == MAX_OUTPUT + 14);
        fs::remove_dir_all(dir).unwrap();
    }
}
