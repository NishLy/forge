//! HTTP remote cache in the bazel-remote layout: `GET`/`PUT {url}/cas/<sha256>` and `{url}/ac/<key>`.
//! With `--remote-exec`, `POST {url}/exec` runs a step on the server (see `server.rs`).
//! A bearer token, if the server wants one, comes from `FORGE_REMOTE_TOKEN`. With `FORGE_REMOTE_TOKEN_URL` it goes to
//! that server only. Redirects never carry it.
//! Every failure is a warning: the build falls back to local work and stops using the remote.

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Remote {
    base: String,
    dead: AtomicBool,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    token: Option<String>,
    #[cfg(target_os = "linux")]
    agent: ureq::Agent,
}

/// The URL that `FORGE_REMOTE_TOKEN` is for. `forge mcp` sets it to nothing if the user didn't set it, so that no URL
/// an assistant picks gets the token.
pub const TOKEN_URL: &str = "FORGE_REMOTE_TOKEN_URL";

impl Remote {
    pub fn new(url: &str) -> Remote {
        let base = url.trim_end_matches('/').to_string();
        let mut token = std::env::var("FORGE_REMOTE_TOKEN").ok().filter(|t| !t.is_empty());
        if token.is_some() && std::env::var_os(TOKEN_URL).is_some_and(|u| u.to_string_lossy().trim_end_matches('/') != base) {
            eprintln!("warning: FORGE_REMOTE_TOKEN is not sent to {base}: {TOKEN_URL} doesn't name that server");
            token = None;
        }
        Remote {
            base,
            dead: AtomicBool::new(false),
            token,
            #[cfg(target_os = "linux")]
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_global(Some(std::time::Duration::from_secs(30)))
                .build()
                .into(),
        }
    }

    /// None on a miss or on any error.
    pub fn get(&self, path: &str) -> Option<Vec<u8>> {
        if self.dead.load(Ordering::Relaxed) {
            return None;
        }
        self.fetch(path).unwrap_or_else(|e| self.fail(e))
    }

    /// true if stored.
    pub fn put(&self, path: &str, body: &[u8]) -> bool {
        !self.dead.load(Ordering::Relaxed) && self.send(path, body).map(|_| true).unwrap_or_else(|e| self.fail(e))
    }

    /// true if the remote has it (HEAD); false on a miss or any error.
    pub fn has(&self, path: &str) -> bool {
        !self.dead.load(Ordering::Relaxed) && self.head(path).unwrap_or_else(|e| self.fail(e))
    }

    /// Run an action on the remote worker. Ok(false) = the worker is unreachable (warned once); Err = the step failed there.
    pub fn exec(&self, action: &[u8]) -> Result<bool> {
        if self.dead.load(Ordering::Relaxed) {
            return Ok(false);
        }
        match self.post("exec", action) {
            Ok(Ok(())) => Ok(true),
            Ok(Err(msg)) => anyhow::bail!("on the remote worker: {msg}"),
            Err(e) => Ok(self.fail(e)),
        }
    }

    fn fail<T: Default>(&self, e: anyhow::Error) -> T {
        // One warning, then stop paying timeouts for a remote that is down.
        if !self.dead.swap(true, Ordering::Relaxed) {
            eprintln!("warning: remote cache {}: {e:#}; continuing without it", self.base);
        }
        T::default()
    }

    #[cfg(target_os = "linux")]
    fn auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(t) => req.header("Authorization", format!("Bearer {t}")),
            None => req,
        }
    }

    #[cfg(target_os = "linux")]
    fn fetch(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let url = format!("{}/{path}", self.base);
        let mut resp = self.auth(self.agent.get(&url)).call()?;
        match resp.status().as_u16() {
            200 => Ok(Some(resp.body_mut().with_config().limit(u64::MAX).read_to_vec()?)),
            404 => Ok(None),
            s => anyhow::bail!("GET {url}: HTTP {s}"),
        }
    }

    #[cfg(target_os = "linux")]
    fn send(&self, path: &str, body: &[u8]) -> Result<()> {
        let url = format!("{}/{path}", self.base);
        let s = self.auth(self.agent.put(&url)).send(body)?.status().as_u16();
        anyhow::ensure!((200..300).contains(&s), "PUT {url}: HTTP {s}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn head(&self, path: &str) -> Result<bool> {
        let url = format!("{}/{path}", self.base);
        match self.auth(self.agent.head(&url)).call()?.status().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            s => anyhow::bail!("HEAD {url}: HTTP {s}"),
        }
    }

    /// Outer Err = transport or server trouble; inner Err = the step's own failure (HTTP 422).
    #[cfg(target_os = "linux")]
    fn post(&self, path: &str, body: &[u8]) -> Result<Result<(), String>> {
        let url = format!("{}/{path}", self.base);
        // A step can run far longer than the 30s a cache transfer gets.
        let req = self.auth(self.agent.post(&url)).config().timeout_global(None).build();
        let mut resp = req.send(body)?;
        match resp.status().as_u16() {
            200 => Ok(Ok(())),
            422 => Ok(Err(resp.body_mut().read_to_string()?)),
            s => anyhow::bail!("POST {url}: HTTP {s}: {}", resp.body_mut().read_to_string().unwrap_or_default()),
        }
    }

    // shortcut: ureq's TLS stack needs a C cross-compiler for the Windows target, so the remote cache is Linux only; upgrade by vendoring a plain-HTTP client or moving ureq to common deps.
    #[cfg(not(target_os = "linux"))]
    fn fetch(&self, _path: &str) -> Result<Option<Vec<u8>>> {
        anyhow::bail!("remote cache is Linux only for now")
    }

    #[cfg(not(target_os = "linux"))]
    fn send(&self, _path: &str, _body: &[u8]) -> Result<()> {
        anyhow::bail!("remote cache is Linux only for now")
    }

    #[cfg(not(target_os = "linux"))]
    fn head(&self, _path: &str) -> Result<bool> {
        anyhow::bail!("remote cache is Linux only for now")
    }

    #[cfg(not(target_os = "linux"))]
    fn post(&self, _path: &str, _body: &[u8]) -> Result<Result<(), String>> {
        anyhow::bail!("remote execution is Linux only for now")
    }
}
