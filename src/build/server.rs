//! `forge cache serve`: the shared build cache over HTTP in the bazel-remote layout the client speaks
//! (`GET`/`HEAD`/`PUT /cas/<sha256>` and `/ac/<key>`), and with `--exec` a remote build worker:
//!
//! `POST /exec` with JSON `{"key", "cmd", "env": {..}, "inputs": "<manifest>", "outputs": [..]}`, where
//! `inputs` is the step's input tree as manifest lines (see `cache.rs`) whose blobs the client
//! has already uploaded to `/cas`. The worker materializes them in a fresh dir under `DIR/exec`, runs
//! `cmd` there, stores the outputs in its CAS and the manifest in `/ac/<key>`, then answers 200 (the body
//! is the manifest), or 422 with the command's output if it failed. The client then pulls `ac/<key>`
//! exactly as on a cache hit. The worker shares the cache's store, so nothing is copied between them.

use super::Step;
use super::cache::{self, Cache, hex, is_digest};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

struct State {
    dir: PathBuf,
    /// sha256 of the token: comparing digests keeps the check constant-time and length-blind.
    token: Option<[u8; 32]>,
    max_bytes: Option<u64>,
    exec: bool,
    /// Bytes in cas/ and ac/, recounted on every eviction; writes in between only add to it.
    used: AtomicU64,
    evicting: Mutex<()>,
    seq: AtomicU64,
}

enum Reply {
    Status(u16, String),
    File(fs::File),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    key: String,
    cmd: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    inputs: String,
    outputs: Vec<String>,
}

const MAX_ACTION: u64 = 16 << 20;
// shortcut: a fixed pool, so 32 long remote steps at once stall cache requests, upgrade to a separate exec pool if workers get busy.
const THREADS: usize = 32;

pub fn serve(listen: &str, dir: &Path, token_file: Option<&Path>, max_size_mb: Option<u64>, exec: bool) -> Result<()> {
    let token = match token_file {
        Some(f) => {
            let t = fs::read_to_string(f).with_context(|| format!("token file {}", f.display()))?;
            let t = t.trim();
            if t.is_empty() {
                bail!("token file {} is empty", f.display());
            }
            Some(Sha256::digest(t.as_bytes()).into())
        }
        None if exec => bail!("--exec runs any command a client sends; it needs --token-file"),
        None if !std::net::ToSocketAddrs::to_socket_addrs(listen).with_context(|| format!("listen on {listen}"))?.all(|a| a.ip().is_loopback()) => {
            bail!("--listen {listen}: whoever reaches this cache can change what others' builds produce; give it a --token-file, or listen on 127.0.0.1")
        }
        None => None,
    };
    let st = State::open(dir, token, max_size_mb.map(|m| m << 20), exec)?;
    let server = tiny_http::Server::http(listen).map_err(|e| anyhow::anyhow!("listen on {listen}: {e}"))?;
    println!("forge cache: serving {} on http://{}{}", dir.display(), server.server_addr(), if exec { " (remote exec on)" } else { "" });
    std::thread::scope(|sc| {
        for _ in 0..THREADS {
            sc.spawn(|| {
                while let Ok(mut req) = server.recv() {
                    let auth = req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().to_string());
                    let (method, url) = (req.method().as_str().to_string(), req.url().to_string());
                    let reply = st.handle(&method, &url, auth.as_deref(), req.as_reader());
                    let _ = match reply {
                        Reply::File(f) => req.respond(tiny_http::Response::from_file(f)),
                        Reply::Status(code, text) => req.respond(tiny_http::Response::from_string(text).with_status_code(code)),
                    };
                }
            });
        }
    });
    Ok(())
}

impl State {
    fn open(dir: &Path, token: Option<[u8; 32]>, max_bytes: Option<u64>, exec: bool) -> Result<State> {
        for sub in ["cas", "ac", "tmp", "exec"] {
            fs::create_dir_all(dir.join(sub)).with_context(|| format!("create {}", dir.join(sub).display()))?;
        }
        let st = State { dir: dir.to_path_buf(), token, max_bytes, exec, used: AtomicU64::new(0), evicting: Mutex::new(()), seq: AtomicU64::new(0) };
        st.evict()?; // counts what is there, and trims it if the limit shrank
        Ok(st)
    }

    fn handle(&self, method: &str, url: &str, auth: Option<&str>, body: &mut dyn Read) -> Reply {
        if let Some(want) = &self.token {
            let got: [u8; 32] = Sha256::digest(auth.and_then(|a| a.strip_prefix("Bearer ")).unwrap_or("").as_bytes()).into();
            if got.iter().zip(want).fold(0, |acc, (a, b)| acc | (a ^ b)) != 0 {
                return Reply::Status(401, "missing or wrong bearer token\n".into());
            }
        }
        let res = match (method, url) {
            ("POST", "/exec") if self.exec => self.exec(body),
            (_, "/exec") => return Reply::Status(404, "remote exec is off (start the server with --exec)\n".into()),
            _ => {
                // Only `/cas/<hex>` and `/ac/<hex>` name an object, so no request path can leave DIR.
                let Some((kind, name)) = url.strip_prefix('/').and_then(|p| p.split_once('/')) else {
                    return Reply::Status(404, "not found\n".into());
                };
                if !matches!(kind, "cas" | "ac") || !is_digest(name) {
                    return Reply::Status(404, "not found\n".into());
                }
                let path = self.dir.join(kind).join(name);
                match method {
                    "GET" | "HEAD" => match fs::File::open(&path) {
                        Ok(f) => {
                            let _ = f.set_modified(SystemTime::now()); // the eviction order: recently read stays
                            return Reply::File(f);
                        }
                        Err(_) => return Reply::Status(404, "not found\n".into()),
                    },
                    "PUT" => self.put(&path, kind == "cas", body),
                    _ => return Reply::Status(405, "method not allowed\n".into()),
                }
            }
        };
        res.unwrap_or_else(|e| Reply::Status(500, format!("{e:#}\n")))
    }

    /// Stream the body to a temp file, check a CAS digest, then rename into place.
    fn put(&self, path: &Path, verify: bool, body: &mut dyn Read) -> Result<Reply> {
        let tmp = self.dir.join("tmp").join(format!("{}-{}", std::process::id(), self.seq.fetch_add(1, Ordering::Relaxed)));
        let res = (|| {
            let mut f = fs::File::create(&tmp)?;
            let (mut h, mut n, mut buf) = (Sha256::new(), 0u64, vec![0; 1 << 16]);
            loop {
                let k = body.read(&mut buf)?;
                if k == 0 {
                    break;
                }
                n += k as u64;
                if self.max_bytes.is_some_and(|m| n > m) {
                    return Ok(Reply::Status(413, "larger than the whole cache\n".into()));
                }
                h.update(&buf[..k]);
                f.write_all(&buf[..k])?;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if verify && hex(&h.finalize()) != name {
                return Ok(Reply::Status(400, "body does not match its sha256\n".into()));
            }
            drop(f);
            fs::rename(&tmp, path)?;
            self.added(n)?;
            Ok(Reply::Status(200, String::new()))
        })();
        let _ = fs::remove_file(&tmp); // gone already after a rename
        res
    }

    // shortcut: the step runs directly on the worker host with the worker's environment, like local steps (not in a container), upgrade to a forge container per action for isolation from the host.
    fn exec(&self, body: &mut dyn Read) -> Result<Reply> {
        let mut text = String::new();
        body.take(MAX_ACTION).read_to_string(&mut text)?;
        let a: Action = match serde_json::from_str(&text) {
            Ok(a) => a,
            Err(e) => return Ok(Reply::Status(400, format!("bad action: {e}\n"))),
        };
        if !is_digest(&a.key) || a.outputs.iter().any(|o| cache::safe_rel(o).is_err()) {
            return Ok(Reply::Status(400, "bad action: key must be a sha256, outputs relative paths\n".into()));
        }
        let work = self.dir.join("exec").join(format!("{}-{}", std::process::id(), self.seq.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&work)?;
        let res = (|| {
            let cache = Cache::open(&self.dir, &work)?;
            // Every tree path is allowed; restore still rejects unsafe paths, bad digests and symlinked parents.
            let paths: Vec<String> = a.inputs.lines().filter_map(|l| l.splitn(3, ' ').nth(2)).map(String::from).collect();
            if let Err(e) = cache.restore(&cache::no_setuid(&a.inputs), &paths) {
                return Ok(Reply::Status(400, format!("input tree: {e:#}\n")));
            }
            let step = Step { cmd: a.cmd, env: a.env, outputs: a.outputs, ..Default::default() };
            if let Err(e) = super::exec(&work, &step) {
                return Ok(Reply::Status(422, format!("{e:#}\n")));
            }
            let manifest = cache.store(&a.key, &step.outputs)?;
            // Overcounts blobs that were already stored; the next eviction recounts.
            let size: u64 = manifest.lines().filter_map(|l| l.split(' ').nth(1)).filter_map(|s| fs::metadata(self.dir.join("cas").join(s)).ok()).map(|m| m.len()).sum();
            self.added(size + manifest.len() as u64)?;
            Ok(Reply::Status(200, manifest))
        })();
        if fs::remove_dir_all(&work).is_err() {
            // Directories that the step or its inputs made read-only.
            let _ = std::process::Command::new("chmod").args(["-R", "u+rwX"]).arg(&work).status();
            let _ = fs::remove_dir_all(&work);
        }
        res
    }

    fn added(&self, n: u64) -> Result<()> {
        let used = self.used.fetch_add(n, Ordering::Relaxed) + n;
        if self.max_bytes.is_some_and(|m| used > m) {
            self.evict()?;
        }
        Ok(())
    }

    /// Delete the least recently used (by mtime, bumped on reads) objects until the store fits the limit.
    // shortcut: rescans the whole store on each eviction, upgrade to an in-memory LRU index for stores with millions of objects.
    fn evict(&self) -> Result<()> {
        let _one = self.evicting.lock().unwrap();
        let mut files = Vec::new();
        for kind in ["cas", "ac"] {
            for e in fs::read_dir(self.dir.join(kind))? {
                let (e, m) = match e.and_then(|e| Ok((e.path(), e.metadata()?))) {
                    Ok(x) => x,
                    Err(_) => continue, // removed under us
                };
                files.push((m.modified()?, m.len(), e));
            }
        }
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if let Some(max) = self.max_bytes {
            files.sort();
            for (_, len, path) in files {
                if total <= max {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total -= len;
                }
            }
        }
        self.used.store(total, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::cache::tests::tmpdir;

    fn status(r: Reply) -> u16 {
        match r {
            Reply::Status(c, _) => c,
            Reply::File(_) => 200,
        }
    }

    fn sha(b: &[u8]) -> String {
        hex(&Sha256::digest(b))
    }

    #[test]
    fn cas_put_is_verified_and_atomic() {
        let d = tmpdir("srv-cas");
        let st = State::open(&d, None, None, false).unwrap();
        let good = sha(b"hello");
        assert_eq!(status(st.handle("PUT", &format!("/cas/{good}"), None, &mut &b"hello"[..])), 200);
        assert_eq!(status(st.handle("PUT", &format!("/cas/{}", sha(b"x")), None, &mut &b"wrong"[..])), 400);
        assert!(!d.join("cas").join(sha(b"x")).exists(), "a rejected body never becomes visible");
        assert_eq!(fs::read_dir(d.join("tmp")).unwrap().count(), 0, "no temp file left");
        assert!(matches!(st.handle("GET", &format!("/cas/{good}"), None, &mut &b""[..]), Reply::File(_)));
        assert_eq!(status(st.handle("HEAD", &format!("/cas/{}", sha(b"x")), None, &mut &b""[..])), 404);
        // AC bodies are manifests, not content-addressed: any body is stored under the key.
        assert_eq!(status(st.handle("PUT", &format!("/ac/{good}"), None, &mut &b"f 00 out\n"[..])), 200);
    }

    #[test]
    fn rejects_paths_outside_the_store() {
        let d = tmpdir("srv-path");
        let st = State::open(&d.join("store"), None, None, false).unwrap();
        fs::write(d.join("secret"), "s").unwrap();
        let h = sha(b"s");
        for url in ["/cas/../secret", "/cas/..%2f..%2fsecret", "/../secret", "/cas/ABC", "/tmp/x", &format!("/cas/{h}/.."), &format!("/stats/{h}"), &format!("/cas//{h}")] {
            assert_eq!(status(st.handle("GET", url, None, &mut &b""[..])), 404, "{url}");
            assert_eq!(status(st.handle("PUT", url, None, &mut &b"s"[..])), 404, "{url}");
        }
    }

    #[test]
    fn eviction_keeps_store_under_limit() {
        let d = tmpdir("srv-evict");
        let st = State::open(&d, None, Some(3000), false).unwrap();
        let blobs: Vec<Vec<u8>> = (0..5u8).map(|i| vec![i; 1000]).collect();
        for (i, b) in blobs.iter().enumerate() {
            assert_eq!(status(st.handle("PUT", &format!("/cas/{}", sha(b)), None, &mut &b[..])), 200);
            let size: u64 = fs::read_dir(d.join("cas")).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
            assert!(size <= 3000, "after put {i}: {size}");
            // Space mtimes apart so the order does not depend on timestamp granularity.
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let has = |i: usize| d.join("cas").join(sha(&blobs[i])).exists();
        assert_eq!((has(0), has(1), has(2), has(3), has(4)), (false, false, true, true, true), "oldest went first");
        assert_eq!(status(st.handle("PUT", &format!("/cas/{}", sha(&[0; 4000])), None, &mut &[0u8; 4000][..])), 413);
    }

    #[test]
    fn eviction_prefers_least_recently_read() {
        let d = tmpdir("srv-lru");
        let st = State::open(&d, None, Some(2000), false).unwrap();
        let (a, b, c) = (vec![1u8; 1000], vec![2u8; 1000], vec![3u8; 1000]);
        for blob in [&a, &b] {
            st.handle("PUT", &format!("/cas/{}", sha(blob)), None, &mut &blob[..]);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        st.handle("GET", &format!("/cas/{}", sha(&a)), None, &mut &b""[..]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        st.handle("PUT", &format!("/cas/{}", sha(&c)), None, &mut &c[..]);
        let has = |x: &[u8]| d.join("cas").join(sha(x)).exists();
        assert_eq!((has(&a), has(&b), has(&c)), (true, false, true));
    }

    #[test]
    fn token_is_required() {
        let d = tmpdir("srv-auth");
        let st = State::open(&d, Some(Sha256::digest(b"s3cret").into()), None, true).unwrap();
        let url = format!("/cas/{}", sha(b"x"));
        for auth in [None, Some("Bearer wrong"), Some("s3cret"), Some("Bearer s3cret2"), Some("Bearer ")] {
            assert_eq!(status(st.handle("GET", &url, auth, &mut &b""[..])), 401, "{auth:?}");
            assert_eq!(status(st.handle("POST", "/exec", auth, &mut &b"{}"[..])), 401, "{auth:?}");
        }
        assert_eq!(status(st.handle("GET", &url, Some("Bearer s3cret"), &mut &b""[..])), 404);
        // An exec worker refuses to start without a token.
        let err = serve("127.0.0.1:0", &d, None, None, true).unwrap_err();
        assert!(err.to_string().contains("--token-file"), "{err}");
        // So does a plain cache that other machines can reach.
        for listen in ["0.0.0.0:0", "[::]:0"] {
            let err = serve(listen, &d, None, None, false).unwrap_err();
            assert!(err.to_string().contains("--token-file"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn exec_runs_in_a_fresh_dir_and_stores_the_result() {
        let d = tmpdir("srv-exec");
        let st = State::open(&d, None, None, true).unwrap();
        let input = b"echo hi";
        st.handle("PUT", &format!("/cas/{}", sha(input)), None, &mut &input[..]);
        let key = sha(b"key");
        let action = serde_json::json!({
            "key": key, "cmd": "mkdir -p out/closed/d && ./run.sh > out/o && chmod 555 out/closed", "env": {},
            "inputs": format!("f755 {} run.sh\n", sha(input)), "outputs": ["out"],
        })
        .to_string();
        let Reply::Status(200, manifest) = st.handle("POST", "/exec", None, &mut action.as_bytes()) else { panic!("exec failed") };
        assert!(manifest.contains(&format!(" {} out/o", sha(b"hi\n"))), "{manifest}");
        assert_eq!(fs::read_to_string(d.join("ac").join(&key)).unwrap(), manifest);
        assert_eq!(fs::read_dir(d.join("exec")).unwrap().count(), 0, "work dir removed");
        let fail = serde_json::json!({"key": key, "cmd": "echo boom; exit 3", "inputs": "", "outputs": []}).to_string();
        let Reply::Status(422, msg) = st.handle("POST", "/exec", None, &mut fail.as_bytes()) else { panic!() };
        assert!(msg.contains("boom"), "{msg}");
        let evil = serde_json::json!({"key": key, "cmd": "true", "inputs": format!("f644 {} ../x\n", sha(input)), "outputs": []}).to_string();
        assert_eq!(status(st.handle("POST", "/exec", None, &mut evil.as_bytes())), 400);
    }
}
