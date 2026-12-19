//! Desired vs observed state: the pure, testable core of the reconciler.

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Starting,
    Healthy,
    Unhealthy,
}

/// One service as the file wants it.
pub struct Want {
    pub replicas: u32,
    /// Hash of everything that needs a new container when it changes (image, cmd, env, ports, volumes, limits).
    pub hash: u64,
    pub depends_on: Vec<String>,
    /// False while a crashed service is backing off.
    pub can_start: bool,
    /// A spec hash whose rollout failed; don't try it again until the file changes.
    pub aborted: Option<u64>,
    /// The spec to run instead of the aborted one, also once no replica of it is left.
    pub good: Option<u64>,
    /// A replica of `hash` ended by itself since the last pass; it is no longer among the seen ones.
    pub crashed: bool,
}

/// A live replica that is not already being stopped.
pub struct Seen {
    pub id: u64,
    pub service: String,
    pub hash: u64,
    pub health: Health,
    /// Healthy for [`settle`]: during a rollout, only then may it take over from an old replica.
    pub settled: bool,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Start { service: String, hash: u64 },
    Stop(u64),
    /// The new spec crashed or never became healthy while old replicas still serve: keep them.
    Abort { service: String, hash: u64 },
}

/// `desired` is in start order (dependencies first).
pub fn plan(desired: &[(String, Want)], seen: &[Seen]) -> Vec<Action> {
    let mut out: Vec<Action> = seen.iter().filter(|s| !desired.iter().any(|(n, _)| *n == s.service)).map(|s| Action::Stop(s.id)).collect();
    for (name, w) in desired {
        let mine: Vec<&Seen> = seen.iter().filter(|s| s.service == *name).collect();
        let live: Vec<&Seen> = mine.iter().copied().filter(|s| s.health != Health::Unhealthy).collect();
        // A failed replica is replaced: stop it here, and the count below starts a new one.
        out.extend(mine.iter().filter(|s| s.health == Health::Unhealthy).map(|s| Action::Stop(s.id)));

        let old_hash = live.iter().find(|s| s.hash != w.hash).map(|s| s.hash);
        let new_failed = w.crashed || mine.iter().any(|s| s.hash == w.hash && s.health == Health::Unhealthy);
        let mut hash = w.hash;
        if w.aborted == Some(w.hash) {
            hash = w.good.or(old_hash).unwrap_or(w.hash);
        } else if let Some(old) = old_hash
            && new_failed
        {
            out.push(Action::Abort { service: name.clone(), hash: w.hash });
            hash = old;
        }
        let (cur, mut old): (Vec<&Seen>, Vec<&Seen>) = live.into_iter().partition(|s| s.hash == hash);
        let (n, total) = (w.replicas as usize, cur.len() + old.len());
        let ready = w.depends_on.iter().all(|d| seen.iter().any(|s| s.service == *d && s.health == Health::Healthy));
        let can_start = ready && w.can_start;
        let settling = cur.iter().any(|s| s.health == Health::Starting || !s.settled);
        let start = |k: usize, out: &mut Vec<Action>| out.extend((0..k).map(|_| Action::Start { service: name.clone(), hash }));

        if total > n {
            // Never retire an old replica before its replacement has proved itself.
            if !old.is_empty() && settling {
                continue;
            }
            // Old spec first, then those of the current spec that aren't healthy, then its newest.
            old.sort_by_key(|s| s.id);
            let mut newest = cur;
            newest.sort_by_key(|s| (s.health == Health::Healthy, std::cmp::Reverse(s.id)));
            out.extend(old.iter().chain(&newest).take(total - n).map(|s| Action::Stop(s.id)));
        } else if total < n {
            if can_start {
                start(n - total, &mut out);
            }
        } else if !old.is_empty() && can_start && !settling {
            // Rolling update: one new replica at a time; the surplus branch retires an old one once it has settled.
            start(1, &mut out);
        }
    }
    out
}

/// Delay before restarting a service after its `fails`-th consecutive failure: 1s, 2s, 4s, ... capped at 30s.
pub fn backoff(fails: u32) -> Duration {
    Duration::from_secs(1u64 << fails.saturating_sub(1).min(5)).min(Duration::from_secs(30))
}

/// A service that ran this long without trouble has recovered; its failures are forgotten.
pub const STABLE: Duration = Duration::from_secs(60);

/// A new replica must stay healthy this long before a rollout retires an old one for it: without a health
/// check, a command that crashes a second later is healthy at first too.
pub const SETTLE: Duration = Duration::from_secs(5);

/// How long a new replica must stay healthy to settle: as long as its checks take to call it unhealthy, so one that
/// fails them right after its first good one never replaces an old replica, and at least [`SETTLE`].
pub fn settle(interval: Duration, retries: u32) -> Duration {
    SETTLE.max(interval * retries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;
    use Health::*;

    fn want(replicas: u32, hash: u64) -> Want {
        Want { replicas, hash, depends_on: vec![], can_start: true, aborted: None, good: None, crashed: false }
    }
    fn seen(id: u64, service: &str, hash: u64, health: Health) -> Seen {
        Seen { id, service: service.into(), hash, health, settled: health == Healthy }
    }
    fn start(service: &str, hash: u64) -> Action {
        Start { service: service.into(), hash }
    }

    #[test]
    fn scales_and_replaces() {
        let d = [("web".to_string(), want(2, 7))];
        assert_eq!(plan(&d, &[]), [start("web", 7), start("web", 7)]);
        // Scale down stops the newest.
        let s = [seen(1, "web", 7, Healthy), seen(2, "web", 7, Healthy), seen(3, "web", 7, Starting)];
        assert_eq!(plan(&d, &s), [Stop(3)]);
        // But never a healthy one while another is still starting.
        let s = [seen(1, "web", 7, Healthy), seen(2, "web", 7, Starting), seen(3, "web", 7, Healthy)];
        assert_eq!(plan(&d, &s), [Stop(2)]);
        // An unhealthy replica is stopped and replaced in the same pass.
        let s = [seen(1, "web", 7, Healthy), seen(2, "web", 7, Unhealthy)];
        assert_eq!(plan(&d, &s), [Stop(2), start("web", 7)]);
        // Services removed from the file are stopped.
        assert_eq!(plan(&[], &s), [Stop(1), Stop(2)]);
        // Steady state does nothing.
        assert_eq!(plan(&d, &[seen(1, "web", 7, Healthy), seen(2, "web", 7, Starting)]), []);
    }

    #[test]
    fn honors_depends_on_and_backoff() {
        let mut web = want(1, 7);
        web.depends_on = vec!["db".into()];
        let d = [("db".to_string(), want(1, 1)), ("web".to_string(), web)];
        assert_eq!(plan(&d, &[]), [start("db", 1)]);
        assert_eq!(plan(&d, &[seen(1, "db", 1, Starting)]), []);
        assert_eq!(plan(&d, &[seen(1, "db", 1, Healthy)]), [start("web", 7)]);
        let mut db = want(1, 1);
        db.can_start = false;
        assert_eq!(plan(&[("db".to_string(), db)], &[]), []);
    }

    #[test]
    fn rolls_one_at_a_time() {
        let d = [("web".to_string(), want(2, 9))];
        // Simulate the controller: apply actions, then let new replicas become healthy.
        let mut s = vec![seen(1, "web", 1, Healthy), seen(2, "web", 1, Healthy)];
        let mut log = vec![];
        for _ in 0..10 {
            let acts = plan(&d, &s);
            if acts.is_empty() {
                break;
            }
            for a in acts {
                match a {
                    Start { hash, .. } => {
                        let id = s.iter().map(|r| r.id).max().unwrap() + 1;
                        log.push(format!("start {id}"));
                        s.push(seen(id, "web", hash, Starting));
                    }
                    Stop(id) => {
                        log.push(format!("stop {id}"));
                        s.retain(|r| r.id != id);
                    }
                    Abort { .. } => unreachable!(),
                }
            }
            // Never fewer than 2 healthy replicas serving at any point.
            assert!(s.iter().filter(|r| r.health == Healthy).count() >= 2, "{log:?}");
            for r in &mut s {
                (r.health, r.settled) = (Healthy, true);
            }
        }
        assert_eq!(log, ["start 3", "stop 1", "start 4", "stop 2"]);
        assert!(s.iter().all(|r| r.hash == 9));
    }

    #[test]
    fn aborts_a_failed_rollout() {
        let d = [("web".to_string(), want(2, 9))];
        let s = [seen(1, "web", 1, Healthy), seen(2, "web", 1, Healthy), seen(3, "web", 9, Unhealthy)];
        assert_eq!(plan(&d, &s), [Stop(3), Abort { service: "web".into(), hash: 9 }]);
        let mut w = want(2, 9);
        w.aborted = Some(9);
        let d = [("web".to_string(), w)];
        assert_eq!(plan(&d, &s[..2]), []);
        // A crashed old replica is replaced with the old spec.
        assert_eq!(plan(&d, &s[..1]), [start("web", 1)]);
    }

    #[test]
    fn a_new_replica_settles_before_an_old_one_goes() {
        let d = [("web".to_string(), want(2, 9))];
        let mut s = vec![seen(1, "web", 1, Healthy), seen(2, "web", 1, Healthy), seen(3, "web", 9, Healthy)];
        s[2].settled = false;
        assert_eq!(plan(&d, &s), []);
        s[2].settled = true;
        assert_eq!(plan(&d, &s), [Stop(1)]);
        // Outside a rollout nothing waits for it: dependents start, and scaling goes both ways.
        let mut web = want(1, 7);
        web.depends_on = vec!["db".into()];
        let mut db = seen(1, "db", 1, Healthy);
        db.settled = false;
        assert_eq!(plan(&[("db".to_string(), want(1, 1)), ("web".to_string(), web)], &[db]), [start("web", 7)]);
        s.iter_mut().for_each(|r| (r.hash, r.settled) = (9, false));
        assert_eq!(plan(&[("web".to_string(), want(4, 9))], &s), [start("web", 9)]);
        assert_eq!(plan(&d, &s), [Stop(3)]);
    }

    #[test]
    fn a_crash_aborts_a_rollout() {
        let mut w = want(2, 9);
        w.crashed = true;
        let d = [("web".to_string(), w)];
        // The crashed replica is gone; the old ones stay.
        let s = [seen(1, "web", 1, Healthy), seen(2, "web", 1, Healthy)];
        assert_eq!(plan(&d, &s), [Abort { service: "web".into(), hash: 9 }]);
        // An old one that ended too is replaced with the old spec.
        assert_eq!(plan(&d, &s[..1]), [Abort { service: "web".into(), hash: 9 }, start("web", 1)]);
        // No rollout, no abort: the same spec starts again.
        assert_eq!(plan(&d, &[seen(1, "web", 9, Healthy)]), [start("web", 9)]);
    }

    #[test]
    fn an_aborted_spec_stays_out_without_old_replicas() {
        let aborted = |hash| {
            let mut w = want(1, hash);
            (w.aborted, w.good) = (Some(9), Some(1));
            [("web".to_string(), w)]
        };
        assert_eq!(plan(&aborted(9), &[]), [start("web", 1)]);
        assert_eq!(plan(&aborted(9), &[seen(1, "web", 1, Healthy)]), []);
        // Another spec in the file is a new rollout.
        assert_eq!(plan(&aborted(5), &[seen(1, "web", 1, Healthy)]), [start("web", 5)]);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let secs: Vec<u64> = (1..=8).map(|f| backoff(f).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
    }
}
