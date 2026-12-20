//! `forge.toml`: the services file shared by `forge dev` (Phase 3) and local orchestration (Phase 4).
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
//! autoscale = { max = 6, cpu = 70, memory = 80 }  # up to 6 while the replicas use over 70% of their CPU or 80% of memory_mb
//! watch = ["web/src"]
//! internet = true              # default; false = project network only
//! egress = ["api.github.com:443", "10.0.0.0/8"]  # if set, the only internet destinations allowed
//! ingress = ["proxy"]          # if set, the only services that may connect to this one
//! export = true                # other projects may link it
//!
//! namespace = "team-a"          # files with the same namespace reach each other's services by name; default: the folder's
//!
//! [links]
//! billing = "billing/api"      # `billing` here reaches service `api` of namespace `billing`, which exports it (TCP)
//! metrics = "billing/statsd:8125/udp"  # TCP, and UDP to port 8125
//! ```
#![allow(dead_code)] // consumers land in Phases 3 and 4

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
    /// Files of one namespace, wherever they are, reach each other's services by name. None: the folder name's.
    pub namespace: Option<String>,
    /// Name in this project -> `namespace/service` that another namespace exports, `:PORT/udp` added for UDP.
    #[serde(default)]
    pub links: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    /// OCI image reference, or a local rootfs directory.
    pub image: Option<String>,
    /// Directory to build the service from (exclusive with `image`).
    pub build: Option<String>,
    /// Replaces the image's CMD, like `forge run ... -- cmd`.
    #[serde(default)]
    pub cmd: Vec<String>,
    /// Same syntax as `forge run -p`.
    #[serde(default)]
    pub ports: Vec<String>,
    /// Same syntax as `forge run -v`.
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default = "one")]
    pub replicas: u32,
    /// `forge up` adds replicas, from `replicas` on, when they are busy.
    pub autoscale: Option<Autoscale>,
    /// Paths whose changes trigger a rebuild/restart in `forge dev`.
    #[serde(default)]
    pub watch: Vec<String>,
    pub health: Option<Health>,
    /// CPU limit per replica in cores (`forge up`, needs cgroup v2 delegation).
    pub cpus: Option<f64>,
    /// Memory limit per replica in MiB (`forge up`, needs cgroup v2 delegation).
    pub memory_mb: Option<u64>,
    /// Capabilities that the containers' root has on top of the default ones, e.g. `NET_ADMIN`.
    #[serde(default)]
    pub cap_add: Vec<String>,
    /// Most processes and threads per replica (`forge up`, needs cgroup v2 delegation of `pids`); default 4096.
    pub pids: Option<u64>,
    /// Outbound internet access; off still leaves the project network.
    #[serde(default = "yes")]
    pub internet: bool,
    /// If set, the only internet destinations allowed: `host[:port]`, `*.domain[:port]`, `ip[/prefix][:port]`.
    #[serde(default)]
    pub egress: Vec<String>,
    /// If set, the only services whose containers may connect to this one.
    #[serde(default)]
    pub ingress: Vec<String>,
    /// Other projects may connect to it through their `[links]`, whatever `ingress` says.
    #[serde(default)]
    pub export: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Autoscale {
    pub max: u32,
    /// The average CPU use to aim for, in percent of `cpus`, or of one core without it.
    #[serde(default = "seventy")]
    pub cpu: u32,
    /// If set, also the average memory use to aim for, in percent of `memory_mb`.
    pub memory: Option<u32>,
    /// If set, also the most time, in percent, that a replica's tasks may wait for CPU, memory or I/O (the
    /// kernel's pressure stall figure, `some avg10`). Needs cgroups; without them it reads as no pressure.
    pub pressure: Option<u32>,
}

/// One `egress` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Egress {
    pub dest: Dest,
    /// None = any port.
    pub port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Dest {
    /// Address and prefix length.
    Net(Ipv4Addr, u8),
    /// A DNS name; `*.example.com` matches subdomains only.
    Name(String),
}

impl Egress {
    pub fn parse(s: &str) -> Result<Egress> {
        let bad = || format!("egress {s:?}: want host[:port], *.domain[:port] or ip[/prefix][:port]");
        let (dest, port) = match s.rsplit_once(':') {
            Some((d, p)) => (d, Some(p.parse::<u16>().ok().filter(|p| *p > 0).with_context(bad)?)),
            None => (s, None),
        };
        let dest = if dest.starts_with(|c: char| c.is_ascii_digit()) && !dest.contains(|c: char| c.is_ascii_alphabetic()) {
            let (ip, len) = dest.split_once('/').unwrap_or((dest, "32"));
            let len: u8 = len.parse().ok().filter(|l| *l <= 32).with_context(bad)?;
            Dest::Net(ip.parse().ok().with_context(bad)?, len)
        } else {
            let name = dest.strip_prefix("*.").unwrap_or(dest);
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
                bail!(bad());
            }
            Dest::Name(dest.to_ascii_lowercase())
        };
        Ok(Egress { dest, port })
    }

    /// Does this rule allow `port` on `ip`, which DNS gave us under `names`?
    pub fn allows(&self, ip: Ipv4Addr, port: u16, names: &[String]) -> bool {
        self.port.is_none_or(|p| p == port)
            && match &self.dest {
                Dest::Net(net, len) => {
                    let mask = u32::MAX.checked_shl(32 - u32::from(*len)).unwrap_or(0);
                    u32::from(ip) & mask == u32::from(*net) & mask
                }
                Dest::Name(_) => names.iter().any(|n| self.names(n)),
            }
    }

    /// May DNS be asked for `name` because of this rule? Also for any name if it allows every address: nothing is kept in then.
    pub fn names(&self, name: &str) -> bool {
        match &self.dest {
            Dest::Net(_, len) => *len == 0,
            Dest::Name(pat) => match pat.strip_prefix("*.") {
                Some(domain) => name.strip_suffix(domain).is_some_and(|sub| sub.ends_with('.') && sub.len() > 1),
                None => name.eq_ignore_ascii_case(pat),
            },
        }
    }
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

/// RFC 1035 label, what Service names need.
pub fn dns_label(s: &str) -> bool {
    s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn word(s: &str, more: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || more.contains(c))
}

/// A `[links]` value: namespace, service, and the port that UDP goes to, if any. TCP goes to whatever port it was for.
pub fn parse_link(to: &str) -> Option<(&str, &str, Option<u16>)> {
    let (to, udp) = match to.strip_suffix("/udp") {
        Some(rest) => {
            let (rest, port) = rest.rsplit_once(':')?;
            (rest, Some(port.parse::<u16>().ok().filter(|p| *p > 0)?))
        }
        None => (to, None),
    };
    // A namespace without `namespace =` is a directory name with every other character made `_`, as `orch::project` does.
    let (ns, service) = to.split_once('/')?;
    (word(ns, "-_") && word(service, "-_.")).then_some((ns, service, udp))
}

/// Would both listen on the same port? `[::]` takes IPv4 connections too.
fn same_port(a: &std::net::SocketAddr, b: &std::net::SocketAddr) -> bool {
    let covers = |x: std::net::IpAddr, y: std::net::IpAddr| x == y || x.is_unspecified() && (x.is_ipv6() || y.is_ipv4());
    a.port() == b.port() && a.port() != 0 && (covers(a.ip(), b.ip()) || covers(b.ip(), a.ip()))
}

fn yes() -> bool {
    true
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
fn seventy() -> u32 {
    70
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(text)?;
        let mut published: Vec<(&str, std::net::SocketAddr, bool)> = vec![];
        for (name, s) in &cfg.services {
            if s.image.is_some() == s.build.is_some() {
                bail!("service {name}: set exactly one of `image` or `build`");
            }
            if s.cpus.is_some_and(|c| c.is_nan() || c <= 0.0) {
                bail!("service {name}: cpus must be > 0");
            }
            crate::caps::with(&s.cap_add).with_context(|| format!("service {name}"))?;
            if s.pids == Some(0) {
                bail!("service {name}: pids must be > 0");
            }
            if let Some(a) = &s.autoscale
                && (s.replicas == 0 || a.max < s.replicas || [Some(a.cpu), a.memory, a.pressure].into_iter().flatten().any(|p| !(1..=100).contains(&p)))
            {
                bail!("service {name}: autoscale needs replicas (the least that run) of 1 or more, a max that isn't below it, and a cpu, memory and pressure of 1 to 100");
            }
            if s.autoscale.as_ref().is_some_and(|a| a.memory.is_some()) && s.memory_mb.is_none() {
                bail!("service {name}: autoscale by memory needs memory_mb, the memory it is a percent of");
            }
            for d in &s.depends_on {
                if !cfg.services.contains_key(d) {
                    bail!("service {name}: depends_on unknown service {d}");
                }
            }
            for d in &s.ingress {
                if !cfg.services.contains_key(d) {
                    bail!("service {name}: ingress names unknown service {d}");
                }
            }
            if !s.internet && !s.egress.is_empty() {
                bail!("service {name}: egress rules need internet = true");
            }
            for e in &s.egress {
                Egress::parse(e).with_context(|| format!("service {name}"))?;
            }
            for p in &s.ports {
                let (addr, _, udp) = crate::parse_port(p).with_context(|| format!("service {name}"))?;
                if let Some((other, taken, _)) = published.iter().find(|(_, a, u)| same_port(a, &addr) && *u == udp) {
                    bail!("service {name}: port {addr} is already published by service {other} ({taken})");
                }
                published.push((name, addr, udp));
            }
        }
        if let Some(ns) = &cfg.namespace
            && !dns_label(ns)
        {
            bail!("namespace {ns:?}: want lowercase letters, digits and -, starting with a letter, as a Kubernetes namespace");
        }
        for (name, to) in &cfg.links {
            if !word(name, "-_.") || cfg.services.contains_key(name) {
                bail!("link {name}: want a name of letters, digits and -_. that no service has");
            }
            if parse_link(to).is_none() {
                bail!("link {name}: want \"namespace/service\" (TCP), or \"namespace/service:PORT/udp\" (UDP to that port too), not {to:?}");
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
        let auto = |s: &str| Config::parse(&format!("[services.a]\nimage = \"x\"\n{s}")).map(|c| c.services["a"].autoscale.clone().unwrap().cpu);
        assert_eq!(auto("autoscale = { max = 3 }").unwrap(), 70);
        assert!(auto("memory_mb = 64\nautoscale = { max = 3, memory = 80, pressure = 20 }").is_ok());
        for bad in ["replicas = 4\nautoscale = { max = 3 }", "replicas = 0\nautoscale = { max = 3 }", "autoscale = { max = 3, cpu = 0 }", "autoscale = { cpu = 50 }", "autoscale = { max = 3, memory = 80 }", "memory_mb = 64\nautoscale = { max = 3, memory = 101 }", "autoscale = { max = 3, pressure = 0 }"] {
            assert!(auto(bad).is_err(), "{bad}");
        }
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
        assert!(Config::parse("[services.a]\nimage='x'\ncap_add=['NET_ADMN']").is_err());
        assert!(err("[services.a]\nimage='x'\npids=0").contains("pids"));
        assert!(err("[services.a]\nimage='x'\ningress=['zz']").contains("unknown service"));
        let ports = |a: &str, b: &str| Config::parse(&format!("[services.a]\nimage='x'\nports=['{a}']\n[services.b]\nimage='x'\nports=['{b}']"));
        for (a, b) in [("127.0.0.1:80:1", "127.0.0.1:80:2"), ("80:1", "127.0.0.1:80:1"), ("[::1]:80:1", "[::]:80:1"), ("127.0.0.1:80:1", "[::]:80:1"), ("53:53/udp", "53:5353/udp")] {
            let e = ports(a, b).unwrap_err().to_string();
            assert!(e.contains("already published by service a"), "{a} {b}: {e}");
        }
        for (a, b) in [("127.0.0.1:80:1", "127.0.0.2:80:1"), ("80:1", "81:1"), ("80:1", "[::1]:80:1"), ("127.0.0.1:0:1", "127.0.0.1:0:1"), ("53:53", "53:53/udp")] {
            ports(a, b).unwrap();
        }
        assert!(Config::parse("[services.a]\nimage='x'\nports=['80:1', '80:2']").is_err());
        assert!(err("[services.a]\nimage='x'\ninternet=false\negress=['a.com']").contains("internet"));
        assert!(Config::parse("[services.a]\nimage='x'\negress=['a.com:0']").is_err());
    }

    #[test]
    fn parses_links() {
        let cfg = Config::parse("[links]\ndb = 'billing/db'\npay = 'my-shop_2/api.v2'\n[services.a]\nimage='x'\nexport=true\n[services.b]\nimage='x'").unwrap();
        assert_eq!(cfg.links["db"], "billing/db");
        assert_eq!(super::parse_link("billing/db"), Some(("billing", "db", None)));
        assert_eq!(super::parse_link("billing/statsd:8125/udp"), Some(("billing", "statsd", Some(8125))));
        assert!(cfg.services["a"].export && !cfg.services["b"].export);
        assert!(cfg.namespace.is_none());
        assert_eq!(Config::parse("namespace = 'team-a2'").unwrap().namespace.as_deref(), Some("team-a2"));
        for bad in ["Team", "a_b", "2a", "a-", ""] {
            assert!(Config::parse(&format!("namespace = '{bad}'")).is_err(), "{bad}");
        }
        for bad in ["db = 'db'", "db = '/db'", "db = 'billing/'", "db = 'a b/db'", "db = 'a/b/c'", "a = 'billing/db'", "'d b' = 'billing/db'", "db = 'billing/db:5432'", "db = 'billing/db:0/udp'", "db = 'billing/db:x/udp'", "db = 'billing/:53/udp'", "db = 'billing/db/udp'"] {
            assert!(Config::parse(&format!("[links]\n{bad}\n[services.a]\nimage='x'")).is_err(), "{bad}");
        }
    }

    #[test]
    fn matches_egress_rules() {
        use super::Egress;
        let ip = |s: &str| s.parse().unwrap();
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let r = |s| Egress::parse(s).unwrap();
        assert!(r("10.0.0.0/8").allows(ip("10.9.8.7"), 22, &[]));
        assert!(!r("10.0.0.0/8").allows(ip("11.0.0.1"), 22, &[]));
        assert!(r("1.1.1.1:53").allows(ip("1.1.1.1"), 53, &[]) && !r("1.1.1.1:53").allows(ip("1.1.1.1"), 80, &[]));
        assert!(r("0.0.0.0/0:443").allows(ip("8.8.8.8"), 443, &[]));
        assert!(r("Example.com:443").allows(ip("9.9.9.9"), 443, &names(&["example.com"])));
        assert!(!r("example.com").allows(ip("9.9.9.9"), 443, &names(&["www.example.com"])));
        assert!(r("*.example.com").allows(ip("9.9.9.9"), 80, &names(&["a.b.example.com"])));
        assert!(!r("*.example.com").allows(ip("9.9.9.9"), 80, &names(&["example.com", "badexample.com"])));
        assert!(Egress::parse("10.0.0.0/33").is_err() && Egress::parse("a b.com").is_err() && Egress::parse("x:y").is_err());
    }
}
