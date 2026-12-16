//! `autoscale` in the services file: how many replicas `forge up` runs, from the CPU they use.

use crate::config::Autoscale;
use std::time::{Duration, Instant};

/// How often the CPU use is looked at.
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

    /// `used` is the CPU of all the service's replicas together, in percent of one replica's `cpus`. It is `partial`
    /// when some of them, such as new ones, aren't in it: then there may be too few replicas, but never too many.
    pub fn look(&mut self, used: f64, partial: bool, min: u32, a: &Autoscale, now: Instant) {
        let target = f64::from(a.cpu);
        let load = used / (f64::from(self.count) * target);
        // Within a tenth of the target is on target, or the count would go up and down.
        let asked = if (0.9..=1.1).contains(&load) { self.count } else { ((used / target).ceil() as u32).clamp(min, a.max) };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_at_once_and_shrinks_when_calm() {
        let a = Autoscale { max: 6, cpu: 70 };
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut s = Scaler::new(1, at(0));
        let mut look = |t, used, partial| {
            s.look(used, partial, 1, &a, at(t));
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
}
