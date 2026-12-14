//! File watching for hot reload: notify events, filtered and debounced into sets of changed services.

use anyhow::{Context, Result};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const DELAY: Duration = Duration::from_millis(200);
// `rootfs` is what a `build` service's build produces; watching it would restart the service twice per edit.
const IGNORED: [&str; 4] = ["target", ".git", "node_modules", "rootfs"];

/// Recursively watch `roots`; the receiver yields every changed path (reads are dropped).
pub fn watcher(roots: &[PathBuf]) -> Result<(RecommendedWatcher, Receiver<PathBuf>)> {
    let (tx, rx) = channel();
    let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res
            && !matches!(ev.kind, EventKind::Access(_))
        {
            ev.paths.into_iter().for_each(|p| drop(tx.send(p)));
        }
    })?;
    for r in roots {
        w.watch(r, RecursiveMode::Recursive).with_context(|| format!("watch {}", r.display()))?;
    }
    Ok((w, rx))
}

/// Whether `path` is under `root` and not inside an ignored directory.
pub fn matches(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rel| !rel.iter().any(|c| IGNORED.iter().any(|i| c == OsStr::new(i))))
}

/// Collects changed services until no event has arrived for DELAY, so an editor's burst of writes is one restart.
#[derive(Default)]
pub struct Debounce {
    pending: BTreeSet<String>,
    due: Option<Instant>,
}

impl Debounce {
    pub fn add(&mut self, services: impl IntoIterator<Item = String>, now: Instant) {
        for s in services {
            self.pending.insert(s);
            self.due = Some(now + DELAY);
        }
    }

    pub fn take(&mut self, now: Instant) -> Option<BTreeSet<String>> {
        if self.due.is_some_and(|d| d <= now) {
            self.due = None;
            return Some(std::mem::take(&mut self.pending));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounces_bursts() {
        let ms = Duration::from_millis;
        let t = Instant::now();
        let mut d = Debounce::default();
        d.add([], t);
        assert!(d.take(t + ms(500)).is_none(), "nothing pending");
        d.add(["a".to_string()], t);
        assert!(d.take(t + ms(100)).is_none());
        d.add(["b".to_string()], t + ms(150)); // extends the quiet period
        assert!(d.take(t + ms(300)).is_none());
        assert_eq!(d.take(t + ms(350)).unwrap(), BTreeSet::from(["a".to_string(), "b".to_string()]));
        assert!(d.take(t + ms(1000)).is_none(), "fires once");
    }

    #[test]
    fn ignores_build_dirs() {
        let root = Path::new("/p/web");
        assert!(matches(root, Path::new("/p/web/src/app.py")));
        assert!(!matches(root, Path::new("/p/web/target/debug/x")));
        assert!(!matches(root, Path::new("/p/web/a/node_modules/b.js")));
        assert!(!matches(root, Path::new("/p/web/.git/index")));
        assert!(!matches(root, Path::new("/p/web/rootfs/bin/app")));
        assert!(!matches(root, Path::new("/p/other/app.py")));
    }
}
