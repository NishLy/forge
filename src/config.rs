//! `fastcon.toml`: the services file shared by `fastcon dev` (Phase 3) and local orchestration (Phase 4).
//!
//! ```toml
//! [services.db]
//! image = "redis:alpine"
//! health = { cmd = ["redis-cli", "ping"], interval_secs = 2 }
//!
//! [services.web]
//! build = "./web"              # built by the build system instead of pulled
//! cmd = ["./server"]
//! ports = ["8080:8000"]
//! volumes = ["./data:/data"]
//! env = { DB = "127.0.0.1:6379" }
//! depends_on = ["db"]
//! replicas = 2
//! watch = ["web/src"]
//! ```
#![allow(dead_code)] // consumers land in Phases 3 and 4

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    /// OCI image reference, or a local rootfs directory.
    pub image: Option<String>,
    /// Directory to build the service from (exclusive with `image`).
    pub build: Option<String>,
    /// Replaces the image's CMD, like `fastcon run ... -- cmd`.
    #[serde(default)]
    pub cmd: Vec<String>,
    /// Same syntax as `fastcon run -p`.
    #[serde(default)]
    pub ports: Vec<String>,
    /// Same syntax as `fastcon run -v`.
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default = "one")]
    pub replicas: u32,
    /// Paths whose changes trigger a rebuild/restart in `fastcon dev`.
    #[serde(default)]
    pub watch: Vec<String>,
    pub health: Option<Health>,
    /// CPU limit per replica in cores (`fastcon up`, needs cgroup v2 delegation).
    pub cpus: Option<f64>,
    /// Memory limit per replica in MiB (`fastcon up`, needs cgroup v2 delegation).
    pub memory_mb: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Health {
    /// Run inside the service's container; exit 0 = healthy.
    pub cmd: Vec<String>,
    #[serde(default = "five")]
    pub interval_secs: u64,
    #[serde(default = "three")]
    pub retries: u32,
}

fn one() -> u32 {
    1
}
fn five() -> u64 {
    5
}
fn three() -> u32 {
    3
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(text)?;
        for (name, s) in &cfg.services {
            if s.image.is_some() == s.build.is_some() {
                bail!("service {name}: set exactly one of `image` or `build`");
            }
            if s.cpus.is_some_and(|c| c.is_nan() || c <= 0.0) {
                bail!("service {name}: cpus must be > 0");
            }
            for d in &s.depends_on {
                if !cfg.services.contains_key(d) {
                    bail!("service {name}: depends_on unknown service {d}");
                }
            }
        }
        cfg.start_order()?;
        Ok(cfg)
    }

    /// Service names with every dependency before its dependents (stable: alphabetical among peers).
    pub fn start_order(&self) -> Result<Vec<&str>> {
        let mut order = Vec::new();
        let mut state = BTreeMap::new(); // name -> false while visiting, true when done
        fn visit<'a>(cfg: &'a Config, name: &'a str, state: &mut BTreeMap<&'a str, bool>, order: &mut Vec<&'a str>) -> Result<()> {
            match state.get(name) {
                Some(true) => return Ok(()),
                Some(false) => bail!("dependency cycle through service {name}"),
                None => {}
            }
            state.insert(name, false);
            for d in &cfg.services[name].depends_on {
                visit(cfg, d, state, order)?;
            }
            state.insert(name, true);
            order.push(name);
            Ok(())
        }
        for name in self.services.keys() {
            visit(self, name, &mut state, &mut order)?;
        }
        Ok(order)
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn parses_and_orders_services() {
        let cfg = Config::parse(
            r#"
            [services.web]
            build = "./web"
            depends_on = ["db", "cache"]
            ports = ["8080:80"]
            [services.cache]
            image = "redis:alpine"
            depends_on = ["db"]
            [services.db]
            image = "postgres:alpine"
            health = { cmd = ["pg_isready"] }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.start_order().unwrap(), ["db", "cache", "web"]);
        assert_eq!(cfg.services["web"].replicas, 1);
        assert_eq!(cfg.services["db"].health.as_ref().unwrap().interval_secs, 5);
    }

    #[test]
    fn rejects_bad_files() {
        let err = |t: &str| Config::parse(t).unwrap_err().to_string();
        assert!(err("[services.a]\nimage='x'\ndepends_on=['b']\n[services.b]\nimage='x'\ndepends_on=['a']").contains("cycle"));
        assert!(err("[services.a]\nimage='x'\ndepends_on=['zz']").contains("unknown service"));
        assert!(err("[services.a]\nimage='x'\nbuild='.'").contains("exactly one"));
        assert!(err("[services.a]").contains("exactly one"));
        assert!(Config::parse("[services.a]\nimage='x'\ntypo=1").is_err());
    }
}
