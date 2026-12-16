//! File watching for hot reload: notify events, filtered and debounced into sets of changed services.

use anyhow::{Context, Result};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant, SystemTime};

const DELAY: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(500);
// `rootfs` is what a `build` service's build produces; watching it would restart the service twice per edit.
// Python in a container with the sources mounted writes `__pycache__` after each edit.
const IGNORED: [&str; 5] = ["target", ".git", "node_modules", "rootfs", "__pycache__"];

/// Watches directories or files recursively: with the kernel's events, or by looking again where there are none.
pub struct Watch {
    _watcher: RecommendedWatcher,
    events: Receiver<PathBuf>,
    polled: Vec<PathBuf>,
    seen: Files,
    next: Instant,
}

/// Each file's time of change and size.
type Files = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

impl Watch {
    pub fn new(roots: &[PathBuf]) -> Result<Watch> {
        let (tx, events) = channel();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res
                && !matches!(ev.kind, EventKind::Access(_))
            {
                ev.paths.into_iter().for_each(|p| drop(tx.send(p)));
            }
        })?;
        let (polled, watched): (Vec<_>, Vec<_>) = roots.iter().cloned().partition(|r| on_9p(r));
        for r in &watched {
            watcher.watch(r, RecursiveMode::Recursive).with_context(|| format!("watch {}", r.display()))?;
        }
        let mut w = Watch { _watcher: watcher, events, polled, seen: Files::new(), next: Instant::now() };
        w.skip();
        Ok(w)
    }

    /// The paths that changed, after waiting up to `wait` for one (reads are dropped).
    pub fn changes(&mut self, wait: Duration) -> Vec<PathBuf> {
        let mut paths: Vec<_> = self.events.recv_timeout(wait).into_iter().collect();
        if !self.polled.is_empty() && Instant::now() >= self.next {
            let old = self.look();
            paths.extend(self.seen.iter().filter(|(p, f)| old.get(*p) != Some(f)).map(|(p, _)| p.clone()));
            paths.extend(old.into_keys().filter(|p| !self.seen.contains_key(p)));
        }
        paths
    }

    /// All that changed until now.
    pub fn drain(&mut self) -> Vec<PathBuf> {
        self.next = Instant::now(); // look at the polled files too
        let mut paths = self.changes(Duration::from_millis(20)); // the last events may be on their way
        paths.extend(self.events.try_iter());
        paths
    }

    /// Forget what changed until now.
    pub fn skip(&mut self) {
        while self.events.try_recv().is_ok() {}
        self.look();
    }

    /// Looks at the polled files; returns how they were the last time.
    fn look(&mut self) -> Files {
        let start = Instant::now();
        let mut now = Files::new();
        self.polled.iter().for_each(|r| list(r, &mut now));
        // At most a fifth of the time goes into looking, however many files there are.
        self.next = Instant::now() + (start.elapsed() * 4).max(POLL);
        std::mem::replace(&mut self.seen, now)
    }
}

/// WSL mounts the Windows drives with 9p, which doesn't report what Windows programs change.
fn on_9p(path: &Path) -> bool {
    nix::sys::statfs::statfs(path).is_ok_and(|s| s.filesystem_type() == nix::sys::statfs::FsType(0x0102_1997))
}

/// Adds `path`, or the files below it outside ignored directories. Links are not followed.
fn list(path: &Path, files: &mut Files) {
    let Ok(meta) = path.symlink_metadata() else { return };
    if !meta.is_dir() {
        files.insert(path.to_path_buf(), (meta.modified().ok(), meta.len()));
        return;
    }
    for e in std::fs::read_dir(path).into_iter().flatten().flatten() {
        if !IGNORED.iter().any(|i| e.file_name() == *i) {
            list(&e.path(), files);
        }
    }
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

    #[test]
    fn polls() {
        let dir = std::env::temp_dir().join(format!("forge-poll-{}", std::process::id()));
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        for d in ["src", "node_modules"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        write("src/a", "1");
        write("src/b", "1");
        let mut w = Watch::new(&[]).unwrap();
        w.polled.push(dir.clone());
        w.skip();
        let mut changes = || {
            w.next = Instant::now();
            let found = w.changes(Duration::ZERO).iter().map(|p| p.strip_prefix(&dir).unwrap().display().to_string()).collect::<Vec<_>>();
            (found, w.next)
        };
        assert!(changes().0.is_empty());
        write("src/a", "22");
        write("src/c", "1");
        write("node_modules/x", "1");
        std::fs::remove_file(dir.join("src/b")).unwrap();
        assert_eq!(changes().0, ["src/a", "src/c", "src/b"]);
        assert!(changes().0.is_empty(), "reported once");
        assert!(changes().1 > Instant::now(), "then waits");
        write("src/a", "333");
        w.skip();
        w.next = Instant::now();
        assert!(w.changes(Duration::ZERO).is_empty(), "skipped");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
