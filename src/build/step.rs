//! One Dockerfile step, run in a process of its own (`forge build-step`, which reads a `Work` from stdin):
//! entering a user namespace is for good. A step works on an overlay of the layers below it, and what it
//! changed, the overlay's upper directory, becomes its layer.

use super::cache::glob_match;
use anyhow::{Context, Result, bail};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::CloneFlags;
use nix::unistd::{Gid, Uid, chown};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, Permissions};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt, lchown, symlink};
use std::path::{Component, Path, PathBuf};

/// Runs with the layers directory as its working directory, which `lower`'s relative paths start from.
#[derive(Serialize, Deserialize)]
pub struct Work {
    /// Overlay `lowerdir`: the layers so far, topmost first, then the base image's rootfs.
    pub lower: String,
    /// The layer to make: gets `fs/` (what changed) and `size`.
    pub out: PathBuf,
    pub op: Op,
}

#[derive(Serialize, Deserialize)]
pub enum Op {
    Run { cmd: Vec<String>, env: Vec<String>, user: String, workdir: String, volumes: Vec<(PathBuf, String, bool)>, net: Option<(u32, std::net::Ipv4Addr)>, leftovers: Vec<String> },
    Copy { from: Source, sources: Vec<String>, ignore: Ignore, dest: String, dest_is_dir: bool, owner: String, mode: Option<u32> },
    Mkdir { path: String, owner: String },
    /// Not a layer: hard-link a base and the layers on it (lowest first) into one plain directory at `out`.
    Flatten { base: Option<PathBuf>, layers: Vec<PathBuf> },
}

#[derive(Serialize, Deserialize)]
pub enum Source {
    Context(PathBuf),
    /// Another stage, as an overlay `lowerdir`.
    Stage(String),
}

/// Compiler caches appear here during `RUN`, and the directory is gone from the layer afterwards.
pub const CACHE_MOUNT: &str = "/run/forge-cache";

pub fn main() -> Result<()> {
    nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL)?; // a killed build takes its step along
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022)); // the same files whoever builds
    let Work { lower, out, op } = serde_json::from_reader(std::io::stdin().lock())?;
    if let Op::Flatten { base, layers } = op {
        crate::linux::enter_userns(CloneFlags::empty())?;
        fs::create_dir_all(&out)?;
        fs::set_permissions(&out, Permissions::from_mode(0o755))?;
        for from in base.iter().chain(&layers) {
            merge(from, &out).with_context(|| format!("assemble the image from {}", from.display()))?;
        }
        return Ok(());
    }
    scratch(&out)?;
    let upper = out.join("upper");
    match op {
        Op::Run { cmd, env, user, workdir, volumes, net, leftovers } => {
            let code = crate::linux::run(&crate::RunSpec {
                name: "build".into(),
                root: lower.into(), // only ever used as the overlay's lowerdir
                cmd,
                env,
                workdir,
                user,
                caps: crate::caps::DEFAULT,
                pids: crate::PIDS,
                volumes: volumes.into_iter().map(|(host, ctr, ro)| crate::Volume { host, ctr, ro }).collect(),
                ports: vec![],
                net: net.map(|(holder, addr)| (holder, Some(addr))),
                scratch: Some(out.clone()),
                keep_scratch: true,
            })?;
            if code != 0 {
                crate::linux::rm_rf(&out);
                std::process::exit(code);
            }
            remove_mount_points(&upper, &leftovers);
        }
        Op::Copy { from, sources, ignore, dest, dest_is_dir, owner, mode } => {
            let root = private_overlay(&lower, &out)?;
            let (src, src_scratch) = match from {
                Source::Context(dir) => (dir, None),
                Source::Stage(lower) => {
                    let dir = out.join("src");
                    scratch(&dir)?;
                    (crate::linux::mount_overlay(&lower, &dir)?, Some(dir))
                }
            };
            let owner = owner_ids(&root, &owner)?;
            copy(&src, &sources, &ignore, &root, &dest, dest_is_dir, owner, mode)?;
            umount2(&root, MntFlags::MNT_DETACH)?;
            if let Some(dir) = src_scratch {
                umount2(&src, MntFlags::MNT_DETACH)?;
                crate::linux::rm_rf(&dir);
            }
        }
        Op::Mkdir { path, owner } => {
            let root = private_overlay(&lower, &out)?;
            make_dirs(&root, &path, owner_ids(&root, &owner)?)?;
            umount2(&root, MntFlags::MNT_DETACH)?;
        }
        Op::Flatten { .. } => unreachable!("handled above"),
    }
    crate::linux::rm_rf(&out.join("merged"));
    crate::linux::rm_rf(&out.join("work"));
    fs::write(out.join("size"), crate::image::list::disk_usage(&upper).to_string())?;
    fs::rename(&upper, out.join("fs"))?;
    Ok(())
}

fn scratch(dir: &Path) -> Result<()> {
    for d in ["upper", "work", "merged"] {
        fs::create_dir_all(dir.join(d))?;
    }
    // The upper directory's mode is the container's `/`, whatever our umask is.
    Ok(fs::set_permissions(dir.join("upper"), Permissions::from_mode(0o755))?)
}

fn private_overlay(lower: &str, dir: &Path) -> Result<PathBuf> {
    crate::linux::enter_userns(CloneFlags::CLONE_NEWNS)?;
    mount(None::<&str>, "/", None::<&str>, MsFlags::MS_REC | MsFlags::MS_PRIVATE, None::<&str>).context("make / private")?;
    crate::linux::mount_overlay(lower, dir)
}

/// The empty files and directories made only to mount something on; `dirs` are forge's own cache mounts.
fn remove_mount_points(upper: &Path, dirs: &[String]) {
    for f in ["etc/hosts", "etc/resolv.conf"] {
        let p = upper.join(f);
        if p.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() == 0) {
            let _ = fs::remove_file(p);
        }
    }
    for dir in dirs {
        let dir = upper.join(dir.trim_start_matches('/'));
        for d in dir.ancestors().take_while(|d| *d != upper) {
            // An opaque directory hides the one below it, which must not come back.
            if is_opaque(d) || fs::remove_dir(d).is_err() {
                break;
            }
        }
    }
}

/// `USER`-style `name[:group]` → ids, from the image's own files; empty is root.
fn owner_ids(root: &Path, owner: &str) -> Result<(u32, u32)> {
    if owner.is_empty() {
        return Ok((0, 0));
    }
    let read = |f| resolve_in(root, Path::new(f)).and_then(|p| Ok(fs::read_to_string(p)?)).unwrap_or_default();
    crate::linux::user_ids(owner, &read("etc/passwd"), &read("etc/group"))
}

/// Where `path` leads inside `root`: symlinks are followed as if `root` were `/`, so none leads out of it.
/// The path, or its end, need not exist.
pub fn resolve_in(root: &Path, path: &Path) -> Result<PathBuf> {
    let parts = |p: &Path| -> Vec<OsString> {
        p.components().filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir)).map(|c| c.as_os_str().to_owned()).collect()
    };
    let mut todo: VecDeque<OsString> = parts(path).into();
    let mut at = root.to_path_buf();
    let mut links = 0;
    while let Some(part) = todo.pop_front() {
        if part == ".." {
            if at != root {
                at.pop();
            }
            continue;
        }
        let next = at.join(&part);
        let Ok(target) = fs::read_link(&next) else {
            at = next;
            continue;
        };
        links += 1;
        if links > 40 {
            bail!("{}: too many symlinks", path.display());
        }
        if target.is_absolute() {
            at = root.to_path_buf();
        }
        for p in parts(&target).into_iter().rev() {
            todo.push_front(p);
        }
    }
    Ok(at)
}

/// Creates `path` and its missing parents; only the new ones get `owner`.
fn make_dirs(root: &Path, path: &str, owner: (u32, u32)) -> Result<PathBuf> {
    let full = resolve_in(root, Path::new(path))?;
    let mut missing: Vec<&Path> = full.ancestors().take_while(|p| p.symlink_metadata().is_err()).collect();
    while let Some(dir) = missing.pop() {
        fs::DirBuilder::new().mode(0o755).create(dir).with_context(|| format!("create {path}"))?;
        set_owner(dir, owner)?;
        fs::set_permissions(dir, Permissions::from_mode(0o755))?;
    }
    if !full.is_dir() {
        bail!("{path} is not a directory in the image");
    }
    Ok(full)
}

fn set_owner(p: &Path, (uid, gid): (u32, u32)) -> Result<()> {
    lchown(p, Some(uid), Some(gid)).with_context(|| format!("give {} to {uid}:{gid} (needs a /etc/subuid range)", p.display()))
}

/// `.dockerignore`: the last pattern that matches a path or one of its parents decides.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Ignore(Vec<(bool, Vec<String>)>);

impl Ignore {
    pub fn parse(text: &str) -> Ignore {
        let lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
        Ignore(
            lines
                .map(|l| {
                    let (keep, pattern) = l.strip_prefix('!').map_or((false, l), |p| (true, p.trim()));
                    (keep, pattern.split('/').filter(|s| !s.is_empty() && *s != ".").map(String::from).collect())
                })
                .filter(|(_, p): &(bool, Vec<String>)| !p.is_empty())
                .collect(),
        )
    }

    fn matches(&self, rel: &Path) -> bool {
        let parts: Vec<_> = rel.iter().map(|p| p.to_string_lossy()).collect();
        let parts: Vec<&str> = parts.iter().map(|p| p.as_ref()).collect();
        let hit = self.0.iter().rev().find(|(_, pattern)| {
            let pattern: Vec<&str> = pattern.iter().map(String::as_str).collect();
            (1..=parts.len()).any(|n| glob_match(&pattern, &parts[..n]))
        });
        hit.is_some_and(|(keep, _)| !keep)
    }

    /// Everything below `root/start` that is not ignored, relative to `root`, parents before children.
    pub fn walk(&self, root: &Path, start: &Path) -> Result<Vec<PathBuf>> {
        let keeps_some = self.0.iter().any(|(keep, _)| *keep);
        let mut out = vec![];
        let mut todo = vec![start.to_path_buf()];
        while let Some(dir) = todo.pop() {
            for e in fs::read_dir(root.join(&dir)).with_context(|| format!("read {}", root.join(&dir).display()))? {
                let e = e?;
                let rel = dir.join(e.file_name());
                let ignored = self.matches(&rel);
                if e.file_type()?.is_dir() && (!ignored || keeps_some) {
                    todo.push(rel.clone());
                }
                if !ignored {
                    out.push(rel);
                }
            }
        }
        out.sort();
        Ok(out)
    }
}

/// `COPY`'s sources, with globs expanded and symlinks followed inside `root`: (path relative to `root`, name).
pub fn expand(root: &Path, sources: &[String], ignore: &Ignore) -> Result<Vec<(PathBuf, OsString)>> {
    let mut out = vec![];
    for source in sources {
        let parts: Vec<&str> = source.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
        let fixed = parts.iter().take_while(|p| !p.contains(['*', '?'])).count();
        let mut found = vec![PathBuf::from_iter(&parts[..fixed])];
        for (i, pattern) in parts.iter().enumerate().skip(fixed) {
            let mut next = vec![];
            for dir in found {
                let abs = resolve_in(root, &dir)?;
                for e in fs::read_dir(&abs).into_iter().flatten() {
                    let name = e?.file_name();
                    if glob_match(&[pattern], &[&name.to_string_lossy()]) && (i + 1 == parts.len() || resolve_in(root, &dir.join(&name))?.is_dir()) {
                        next.push(dir.join(name));
                    }
                }
            }
            next.sort();
            found = next;
        }
        let before = out.len();
        for path in found {
            let full = resolve_in(root, &path)?;
            let rel = full.strip_prefix(root)?.to_path_buf();
            // An ignored directory can still hold files a `!` pattern keeps.
            if full.symlink_metadata().is_ok() && (rel.as_os_str().is_empty() || !ignore.matches(&rel) || full.is_dir() && !ignore.walk(root, &rel)?.is_empty()) {
                out.push((rel, path.file_name().unwrap_or_default().to_owned()));
            }
        }
        if out.len() == before {
            bail!("{source} was not found (or .dockerignore leaves it out)");
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn copy(src: &Path, sources: &[String], ignore: &Ignore, root: &Path, dest: &str, dest_is_dir: bool, owner: (u32, u32), mode: Option<u32>) -> Result<()> {
    let found = expand(src, sources, ignore)?;
    let dest_is_dir = dest_is_dir || found.len() > 1 || resolve_in(root, Path::new(dest))?.is_dir();
    for (rel, name) in found {
        if src.join(&rel).is_dir() {
            // A directory's contents are copied, not the directory itself.
            make_dirs(root, dest, owner)?;
            for entry in ignore.walk(src, &rel)? {
                let to = Path::new(dest).join(entry.strip_prefix(&rel)?);
                copy_entry(&src.join(&entry), root, &to, owner, mode)?;
            }
        } else if dest_is_dir {
            copy_entry(&src.join(&rel), root, &Path::new(dest).join(name), owner, mode)?;
        } else {
            copy_entry(&src.join(&rel), root, Path::new(dest), owner, mode)?;
        }
    }
    Ok(())
}

/// One file, symlink or (without its contents) directory, to `to` inside `root`.
fn copy_entry(from: &Path, root: &Path, to: &Path, owner: (u32, u32), mode: Option<u32>) -> Result<()> {
    let meta = from.symlink_metadata()?;
    let parent = to.parent().unwrap_or(Path::new("/"));
    let dir = make_dirs(root, parent.to_str().context("path is not UTF-8")?, owner)?;
    let target = dir.join(to.file_name().context("COPY needs a file name")?);
    let at = || format!("copy to {}", to.display());
    let there = target.symlink_metadata();
    if meta.is_dir() {
        // Through a symlink to a directory, e.g. /bin, not over it.
        if there.is_ok() && resolve_in(root, to)?.is_dir() {
            return Ok(());
        }
        if there.is_ok() {
            bail!("{} is not a directory in the image", to.display());
        }
        fs::create_dir(&target).with_context(at)?;
    } else {
        match there {
            Ok(m) if m.is_dir() => bail!("{} is a directory in the image", to.display()),
            Ok(_) => fs::remove_file(&target).with_context(at)?,
            Err(_) => {}
        }
        if meta.is_symlink() {
            symlink(fs::read_link(from)?, &target).with_context(at)?;
            return set_owner(&target, owner);
        }
        if !meta.is_file() {
            return Ok(()); // sockets and pipes
        }
        fs::copy(from, &target).with_context(at)?;
    }
    set_owner(&target, owner)?; // before the mode: it clears setuid bits
    fs::set_permissions(&target, Permissions::from_mode(mode.unwrap_or(meta.mode()) & 0o7777))?;
    if meta.is_file() {
        // Compilers such as cargo compare file times.
        fs::File::open(&target)?.set_modified(meta.modified()?).with_context(at)?;
    }
    Ok(())
}

/// Applies a layer, or a plain directory, to `to`: files are hard-linked, so this takes no space.
fn merge(from: &Path, to: &Path) -> Result<()> {
    for e in fs::read_dir(from)? {
        let (from, name) = { let e = e?; (e.path(), e.file_name()) };
        let to = to.join(name);
        let meta = from.symlink_metadata()?;
        let there = to.symlink_metadata();
        if meta.file_type().is_char_device() {
            // Overlayfs's mark for a deleted file; images have no other devices (see `image::apply_layer`).
            remove(&to)?;
        } else if meta.is_dir() {
            if there.is_ok_and(|t| !t.is_dir()) || is_opaque(&from) {
                remove(&to)?;
            }
            if to.symlink_metadata().is_err() {
                fs::create_dir(&to)?;
            }
            chown(&to, Some(Uid::from_raw(meta.uid())), Some(Gid::from_raw(meta.gid())))?;
            fs::set_permissions(&to, Permissions::from_mode(meta.mode() & 0o7777))?;
            merge(&from, &to)?;
        } else {
            remove(&to)?;
            fs::hard_link(&from, &to).with_context(|| format!("link {}", from.display()))?;
        }
    }
    Ok(())
}

fn remove(p: &Path) -> Result<()> {
    match p.symlink_metadata() {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p)?,
        Ok(_) => fs::remove_file(p)?,
        Err(_) => {}
    }
    Ok(())
}

/// A directory that replaces the one below it instead of adding to it.
fn is_opaque(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
    let mut value = [0u8; 1];
    let n = unsafe { libc::lgetxattr(path.as_ptr(), c"user.overlay.opaque".as_ptr(), value.as_mut_ptr().cast(), 1) };
    n == 1 && value[0] == b'y'
}

#[cfg(test)]
mod tests {
    use super::super::cache::tests::tmpdir;
    use super::*;

    fn names(v: Vec<PathBuf>) -> Vec<String> {
        v.into_iter().map(|p| p.display().to_string()).collect()
    }

    #[test]
    fn dockerignore_keeps_and_drops() {
        let d = tmpdir("dockerignore");
        for f in ["a.txt", "src/main.rs", "src/x.log", "target/out", "docs/a.md", "docs/keep.md", "sub/target/y"] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), f).unwrap();
        }
        let i = Ignore::parse("# no\n/target/\n**/*.log\ndocs\n!docs/keep.md\n");
        assert_eq!(names(i.walk(&d, Path::new("")).unwrap()), ["a.txt", "docs/keep.md", "src", "src/main.rs", "sub", "sub/target", "sub/target/y"]);
        assert!(expand(&d, &["target".into()], &i).is_err());
        assert_eq!(expand(&d, &["docs".into()], &i).unwrap().len(), 1);
        assert_eq!(expand(&d, &["./*.txt".into(), "s*/main.rs".into()], &i).unwrap().into_iter().map(|e| e.1).collect::<Vec<_>>(), ["a.txt", "main.rs"]);
    }

    #[test]
    fn symlinks_never_lead_out_of_the_root() {
        let d = tmpdir("resolve");
        fs::create_dir_all(d.join("usr/bin")).unwrap();
        symlink("usr/bin", d.join("bin")).unwrap();
        symlink("/etc", d.join("abs")).unwrap();
        symlink("../../../../etc/passwd", d.join("usr/up")).unwrap();
        symlink("loop", d.join("loop")).unwrap();
        let r = |p: &str| resolve_in(&d, Path::new(p)).map(|p| p.strip_prefix(&d).unwrap().display().to_string());
        assert_eq!(r("/bin/sh").unwrap(), "usr/bin/sh");
        assert_eq!(r("abs/shadow").unwrap(), "etc/shadow");
        assert_eq!(r("usr/up").unwrap(), "etc/passwd");
        assert_eq!(r("../../x").unwrap(), "x");
        assert!(r("loop").is_err());
    }

    #[test]
    fn merges_layers_as_overlayfs_shows_them() {
        let d = tmpdir("merge");
        let (a, b, out) = (d.join("a"), d.join("b"), d.join("out"));
        for (p, text) in [("a/f", "old"), ("a/dir/x", "x"), ("a/was-dir/y", "y"), ("b/f", "new"), ("b/dir/z", "z"), ("b/was-dir", "file")] {
            fs::create_dir_all(d.join(p).parent().unwrap()).unwrap();
            fs::write(d.join(p), text).unwrap();
        }
        fs::create_dir(&out).unwrap();
        merge(&a, &out).unwrap();
        merge(&b, &out).unwrap();
        let read = |p: &str| fs::read_to_string(out.join(p)).unwrap();
        assert_eq!((read("f"), read("dir/x"), read("dir/z"), read("was-dir")), ("new".into(), "x".into(), "z".into(), "file".into()));
        assert_eq!(fs::read_to_string(a.join("f")).unwrap(), "old", "the layer itself is untouched");
    }
}
