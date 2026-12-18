//! `autoscale` in the services file: how many replicas `forge up` runs, from the CPU and memory they use and the
//! pressure they are under.

use crate::config::Autoscale;
use std::time::{Duration, Instant};

/// How often the use is looked at.
pub const EVERY: Duration = Duration::from_secs(5);
/// Fewer replicas only once that has been enough for this long.
const CALM: Duration = Duration::from_secs(60);

pub struct Scaler {
    pub count: u32,
    /// What each look in the last `CALM` asked for.
    recent: Vec<(Instant, u32)>,
}

impl Scaler {
    pub fn new(count: u32, now: Instant) -> Scaler {
        Scaler { count, recent: vec![(now, count)] }
    }

    /// `need` is how many replicas would be on target: the use of all the service's replicas together, in percent
    /// of what one has, over the target, for whichever of CPU, memory and pressure asks for most (see [`need`]).
    /// It is `partial` when some replicas, such as new ones, aren't in it: then there may be too few, but never too many.
    pub fn look(&mut self, need: f64, partial: bool, min: u32, a: &Autoscale, now: Instant) {
        let load = need / f64::from(self.count);
        // Within a tenth of the target is on target, or the count would go up and down.
        let asked = if (0.9..=1.1).contains(&load) { self.count } else { (need.ceil() as u32).clamp(min, a.max) };
        if partial && asked < self.count {
            return;
        }
        self.recent.retain(|(t, _)| now - *t < CALM);
        self.recent.push((now, asked));
        let most = self.recent.iter().map(|r| r.1).max().unwrap_or(asked);
        // Up at once, down only to the most that was asked for lately.
        self.count = if asked > self.count { asked } else { self.count.min(most) };
    }
}

/// Total use, each in percent of one replica's share -> the replicas needed, and the use and unit of whichever of
/// CPU, memory and pressure asks for most.
pub fn need(a: &Autoscale, cpu: f64, memory: f64, pressure: f64) -> (f64, f64, &'static str) {
    let each = [(Some(a.cpu), cpu, "% CPU"), (a.memory, memory, "% of memory_mb"), (a.pressure, pressure, "% pressure")];
    let need = each.into_iter().filter_map(|(t, used, unit)| Some((used / f64::from(t?), used, unit)));
    need.fold((0.0, cpu, "% CPU"), |most, n| if n.0 > most.0 { n } else { most })
}

/// The share of time, in percent, that some of a cgroup's tasks waited for CPU, memory or I/O lately: the most of the three.
pub fn pressure(cgroup: &std::path::Path) -> Option<f64> {
    let some = |res: &str| -> Option<f64> {
        let text = std::fs::read_to_string(cgroup.join(format!("{res}.pressure"))).ok()?;
        text.lines().find_map(|l| l.strip_prefix("some "))?.split(' ').find_map(|f| f.strip_prefix("avg10="))?.parse().ok()
    };
    ["cpu", "memory", "io"].into_iter().filter_map(some).reduce(f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_at_once_and_shrinks_when_calm() {
        let a = Autoscale { max: 6, cpu: 70, memory: None, pressure: None };
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut s = Scaler::new(1, at(0));
        let mut look = |t, used, partial| {
            s.look(need(&a, used, 0.0, 0.0).0, partial, 1, &a, at(t));
            s.count
        };
        assert_eq!(look(5, 75.0, false), 1, "close to the target");
        assert_eq!(look(10, 100.0, false), 2);
        assert_eq!(look(15, 100.0, true), 2, "the new one isn't measured yet");
        assert_eq!(look(20, 200.0, false), 3);
        assert_eq!(look(25, 900.0, false), 6, "no more than max");
        assert_eq!(look(30, 0.0, true), 6, "unmeasured is not idle");
        assert_eq!(look(35, 120.0, false), 6);
        assert_eq!(look(84, 10.0, false), 6);
        assert_eq!(look(86, 10.0, false), 2, "the most of the last minute");
        assert_eq!(look(146, 0.0, false), 1, "no fewer than min");
    }

    #[test]
    fn the_metric_that_asks_most_counts() {
        let a = Autoscale { max: 6, cpu: 70, memory: Some(80), pressure: Some(20) };
        assert_eq!(need(&a, 70.0, 160.0, 10.0), (2.0, 160.0, "% of memory_mb"));
        assert_eq!(need(&a, 70.0, 80.0, 60.0), (3.0, 60.0, "% pressure"));
        assert_eq!(need(&a, 140.0, 0.0, 0.0), (2.0, 140.0, "% CPU"));
        let cpu_only = Autoscale { memory: None, pressure: None, ..a };
        assert_eq!(need(&cpu_only, 70.0, 900.0, 900.0), (1.0, 70.0, "% CPU"), "unset targets don't count");
    }

    #[test]
    fn reads_pressure_stall_files() {
        let dir = std::env::temp_dir().join(format!("forge-psi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cpu.pressure"), "some avg10=12.50 avg60=3.00 avg300=1.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n").unwrap();
        std::fs::write(dir.join("io.pressure"), "some avg10=30.25 avg60=0.00 avg300=0.00 total=1\n").unwrap();
        assert_eq!(pressure(&dir), Some(30.25), "the most of cpu and io; memory missing");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(pressure(&dir), None);
    }
}
