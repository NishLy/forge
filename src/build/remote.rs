//! HTTP remote cache in the bazel-remote layout: `GET`/`PUT {url}/cas/<sha256>` and `{url}/ac/<key>`.
//! Every failure is a warning: the build falls back to local work and stops using the remote.

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Remote {
    base: String,
    dead: AtomicBool,
    #[cfg(target_os = "linux")]
    agent: ureq::Agent,
}

impl Remote {
    pub fn new(url: &str) -> Remote {
        Remote {
            base: url.trim_end_matches('/').to_string(),
            dead: AtomicBool::new(false),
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

    fn fail<T: Default>(&self, e: anyhow::Error) -> T {
        // One warning, then stop paying timeouts for a remote that is down.
        if !self.dead.swap(true, Ordering::Relaxed) {
            eprintln!("warning: remote cache {}: {e:#}; continuing without it", self.base);
        }
        T::default()
    }

    #[cfg(target_os = "linux")]
    fn fetch(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let url = format!("{}/{path}", self.base);
        let mut resp = self.agent.get(&url).call()?;
        match resp.status().as_u16() {
            200 => Ok(Some(resp.body_mut().with_config().limit(u64::MAX).read_to_vec()?)),
            404 => Ok(None),
            s => anyhow::bail!("GET {url}: HTTP {s}"),
        }
    }

    #[cfg(target_os = "linux")]
    fn send(&self, path: &str, body: &[u8]) -> Result<()> {
        let url = format!("{}/{path}", self.base);
        let s = self.agent.put(&url).send(body)?.status().as_u16();
        anyhow::ensure!((200..300).contains(&s), "PUT {url}: HTTP {s}");
        Ok(())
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
}
