//! What the desktop app shows about replicas and volumes: stats, files, named volumes. All JSON.

use super::health::container_init;
use super::{alive, read_state, volumes_dir};
use crate::image::{data_dir, list::disk_usage, list::remove_tree};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const MAX_ENTRIES: usize = 2000;

/// The subdirectories of `dir`, sorted; empty if it doesn't exist.
pub(super) fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

/// `forge run` pid of a live replica.
pub fn replica_pid(file: &Path, name: &str) -> Result<u32> {
    let (_, project) = super::own_project(file)?;
    let st = read_state(&project).with_context(|| format!("project {project} is not running"))?;
    let r = st.replicas.iter().find(|r| r.name == name && alive(r.pid, &r.name));
    r.map(|r| r.pid).with_context(|| format!("{name} is not running in project {project}"))
}

/// Counters of every live replica. CPU and network only grow, so a caller gets rates from two calls.
pub fn stats() -> Value {
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    let mut procs: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for pid in fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()) {
        let Some((ppid, ticks, pages)) = fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|s| parse_stat(&s)) else { continue };
        procs.insert(pid, (ticks * 1_000_000 / tick, pages * page));
        kids.entry(ppid).or_default().push(pid);
    }
    let mut rows = vec![];
    for project in names(&data_dir().join("orch")) {
        for r in read_state(&project).map(|s| s.replicas).unwrap_or_default() {
            let Some(init) = alive(r.pid, &r.name).then(|| container_init(r.pid)).flatten() else { continue };
            let (mut cpu, mut rss, mut pids) = (0, 0, 0);
            let mut todo = vec![init as u32];
            while let Some(p) = todo.pop() {
                let (c, m) = procs.get(&p).copied().unwrap_or_default();
                (cpu, rss, pids) = (cpu + c, rss + m, pids + 1);
                todo.extend(kids.get(&p).into_iter().flatten());
            }
            // Without a cgroup this is the sum of the processes' RSS, which counts shared pages once per process.
            let current = r.cgroup.as_ref().and_then(|c| fs::read_to_string(c.join("memory.current")).ok()?.trim().parse().ok());
            let (rx, tx) = fs::read_to_string(format!("/proc/{init}/net/dev")).map(|s| net_bytes(&s)).unwrap_or_default();
            rows.push(json!({"project": project, "name": r.name, "cpu_usec": cpu, "memory": current.unwrap_or(rss), "pids": pids, "rx": rx, "tx": tx}));
        }
    }
    rows.into()
}

/// `/proc/PID/stat` -> (parent, CPU ticks including reaped children, resident pages).
fn parse_stat(s: &str) -> Option<(u32, u64, u64)> {
    // The command name may hold spaces and parentheses; fields count from after its closing one.
    let f: Vec<&str> = s.rsplit_once(')')?.1.split_whitespace().collect();
    let n = |i: usize| f.get(i)?.parse::<u64>().ok();
    Some((n(1)? as u32, n(11)? + n(12)? + n(13)? + n(14)?, n(21)?))
}

/// `/proc/PID/net/dev` -> bytes received and sent, loopback left out.
fn net_bytes(s: &str) -> (u64, u64) {
    let links = s.lines().filter_map(|l| l.split_once(':')).filter(|(n, _)| n.trim() != "lo");
    links.fold((0, 0), |(rx, tx), (_, v)| {
        let n: Vec<u64> = v.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        (rx + n.first().unwrap_or(&0), tx + n.get(8).unwrap_or(&0))
    })
}

/// Every project's named volumes, and the running replicas that mount them.
pub fn volumes() -> Result<Value> {
    let mut mounts: Vec<(String, String)> = vec![]; // (-v argument, project/replica)
    for project in names(&data_dir().join("orch")) {
        for r in read_state(&project).map(|s| s.replicas).unwrap_or_default() {
            if let Some((_, vols)) = alive(r.pid, &r.name).then(|| crate::run_args(r.pid)).flatten() {
                mounts.extend(vols.into_iter().map(|v| (v, format!("{project}/{}", r.name))));
            }
        }
    }
    let mut found = vec![];
    for project in names(&data_dir().join("volumes")) {
        for name in names(&volumes_dir(&project)) {
            let host = volumes_dir(&project).join(&name);
            let prefix = format!("{}:", host.display());
            let used: Vec<&String> = mounts.iter().filter(|(v, _)| v.starts_with(&prefix)).map(|(_, r)| r).collect();
            found.push((project.clone(), name, host, json!(used)));
        }
    }
    if !found.is_empty() {
        let _ = crate::linux::enter_userns(nix::sched::CloneFlags::empty()); // volume files belong to subuids; without it sizes come out low
    }
    Ok(found.iter().map(|(project, name, host, used)| json!({"project": project, "name": name, "size": disk_usage(host), "used_by": used})).collect())
}

/// `PROJECT/NAME` -> its existing host directory.
fn volume_dir(volume: &str) -> Result<(String, PathBuf)> {
    let part = |s: &str| !s.is_empty() && s != "." && s != ".." && !s.contains('/');
    let (project, name) = volume.split_once('/').filter(|(p, n)| part(p) && part(n)).with_context(|| format!("volume {volume:?}: want PROJECT/NAME"))?;
    let dir = volumes_dir(project).join(name);
    if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        bail!("no volume {volume}");
    }
    Ok((project.into(), dir))
}

/// Delete a named volume and its data.
pub fn volume_rm(volume: &str) -> Result<()> {
    let (project, dir) = volume_dir(volume)?;
    // The controller would restart a replica onto the missing directory, so it has to be stopped, not only the replica.
    let busy = read_state(&project).is_some_and(|s| alive(s.controller, "up") || s.replicas.iter().any(|r| alive(r.pid, &r.name)));
    if busy || mounted(&dir) {
        bail!("volume {volume} is in use; stop project {project} first");
    }
    remove_tree(&dir)
}

/// Does any `forge run` on this machine (`forge dev`, a manual `-v`) mount this directory?
fn mounted(dir: &Path) -> bool {
    let prefix = format!("{}:", dir.display());
    let procs = fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok());
    procs.filter_map(crate::run_args).any(|(_, vols)| vols.iter().any(|v| v.starts_with(&prefix)))
}

/// See paths the way a replica does. Returns its `/proc/PID/mountinfo`, which can't be read once inside.
pub fn enter_replica(file: &Path, name: &str) -> Result<String> {
    let init = container_init(replica_pid(file, name)?).with_context(|| format!("{name}: container is not up"))?;
    let mounts = fs::read_to_string(format!("/proc/{init}/mountinfo")).context("read the container's mounts")?;
    crate::dev::enter(init as u32, &["user", "mnt"])?;
    Ok(mounts)
}

/// Make a volume the root directory, so a symlink in it can't lead to the host's files.
pub fn enter_volume(volume: &str) -> Result<()> {
    let (_, dir) = volume_dir(volume)?;
    crate::linux::enter_userns(nix::sched::CloneFlags::empty())?;
    nix::unistd::chroot(&dir).context("chroot")?;
    Ok(std::env::set_current_dir("/")?)
}

/// A directory's entries, directories first.
pub fn list(path: &Path) -> Result<Value> {
    let mut rows = vec![];
    for e in fs::read_dir(path).with_context(|| format!("open {}", path.display()))? {
        let e = e?;
        let Ok(m) = e.metadata() else { continue }; // vanished, as /proc entries do
        let kind = match m.file_type() {
            t if t.is_dir() => "dir",
            t if t.is_file() => "file",
            t if t.is_symlink() => "link",
            _ => "other",
        };
        rows.push((kind != "dir", e.file_name().to_string_lossy().into_owned(), kind, m, e.path()));
    }
    rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let cut = rows.len() > MAX_ENTRIES;
    rows.truncate(MAX_ENTRIES);
    let entries: Vec<Value> = rows
        .iter()
        .map(|(_, name, kind, m, p)| {
            let link = fs::read_link(p).ok().map(|t| t.to_string_lossy().into_owned());
            // A link to a directory opens like one.
            json!({"name": name, "kind": kind, "dir": p.is_dir(), "link": link, "size": m.len(), "mode": format!("{:o}", m.permissions().mode() & 0o7777), "modified": m.mtime()})
        })
        .collect();
    Ok(json!({"entries": entries, "truncated": cut}))
}

/// Open only regular files; anything else (a pipe, a device) could block or never end.
fn regular(path: &Path) -> Result<()> {
    if !fs::metadata(path).with_context(|| format!("open {}", path.display()))?.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    Ok(())
}

pub fn cat(path: &Path) -> Result<()> {
    regular(path)?;
    io::copy(&mut fs::File::open(path)?, &mut io::stdout().lock()).with_context(|| format!("read {}", path.display()))?;
    Ok(())
}

/// Replace a file's content with stdin, in place so it keeps its owner and mode.
pub fn write(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_ok() {
        regular(path)?;
    }
    let ctx = || format!("write {}", path.display());
    io::copy(&mut io::stdin().lock(), &mut fs::File::create(path).with_context(ctx)?).with_context(ctx)?;
    Ok(())
}

/// `mountinfo`: the mounts of the place `path` is in.
pub fn delete(path: &Path, mountinfo: &str) -> Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        bail!("{} cannot be deleted", path.display()); // `/`, `..`
    };
    // A mount can't be removed, but trying would first empty the volume or host directory behind it.
    let real = parent.canonicalize().with_context(|| format!("open {}", parent.display()))?.join(name);
    if holds_mount(&real, mountinfo) {
        bail!("{} is, or contains, a volume or another mount; delete the files inside it instead", path.display());
    }
    let dir = path.symlink_metadata().with_context(|| format!("open {}", path.display()))?.is_dir();
    if dir { fs::remove_dir_all(path) } else { fs::remove_file(path) }.with_context(|| format!("delete {}", path.display()))
}

/// Is a mount point at or below `path`?
fn holds_mount(path: &Path, mountinfo: &str) -> bool {
    // mountinfo escapes these four characters.
    let path = path.to_string_lossy().replace('\\', "\\134").replace(' ', "\\040").replace('\t', "\\011").replace('\n', "\\012");
    mountinfo.lines().filter_map(|l| l.split(' ').nth(4)).any(|m| Path::new(m).starts_with(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_mounts_at_and_below_a_path() {
        let info = "1 0 0:1 / / rw - overlay o rw\n2 1 8:1 /x /srv/my\\040data rw - ext4 /dev/a rw\n";
        for p in ["/srv", "/srv/my data"] {
            assert!(holds_mount(Path::new(p), info), "{p}");
        }
        for p in ["/srv/my", "/srv/my data/file", "/etc"] {
            assert!(!holds_mount(Path::new(p), info), "{p}");
        }
    }

    #[test]
    fn parses_proc_files() {
        let s = "42 (a b) c) S 7 1 1 0 -1 0 0 0 0 0 10 20 3 4 20 0 1 0 99 4096 55 18446744073709551615";
        assert_eq!(parse_stat(s), Some((7, 37, 55)));
        assert_eq!(parse_stat("garbage"), None);
        let dev = "Inter-| Receive | Transmit\n face |bytes packets|bytes\n    lo: 9 0 0 0 0 0 0 0 9 0 0 0 0 0 0 0\n  eth0: 100 1 0 0 0 0 0 0 200 1 0 0 0 0 0 0\n";
        assert_eq!(net_bytes(dev), (100, 200));
    }

    #[test]
    fn volume_names_stay_inside_the_volumes_dir() {
        for v in ["", "a", "/", "a/", "/a", "../a", "a/..", "a/../b", "./a", "a/b/c"] {
            let e = volume_dir(v).unwrap_err().to_string();
            assert!(e.contains("PROJECT/NAME"), "{v:?}: {e}");
        }
    }
}
