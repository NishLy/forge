//! Content-addressed build cache: `cas/<sha256>` holds file blobs, `ac/<key>` holds a step's output
//! manifest, a line each for its files `f<mode> <sha256> <path>`, links `l <sha256 of the target> <path>` and
//! directories `d<mode> - <path>`. Modes are octal. A blob that doesn't match its hash any more counts as missing.

use super::Step;
use super::remote::Remote;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

pub struct Cache {
    dir: PathBuf,
    root: PathBuf,
    stats_file: PathBuf,
    /// rel path -> (size, mtime ns, sha256): lets unchanged files skip rehashing.
    stats: Mutex<HashMap<String, (u64, u128, String)>>,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A lowercase sha256 hex digest; also what makes blob and action names safe as file names.
pub fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A relative path that stays inside the project (no `..`, no root, no drive prefix).
pub fn safe_rel(p: &str) -> Result<PathBuf> {
    let path: PathBuf = Path::new(p).components().filter(|c| *c != Component::CurDir).collect();
    if path.as_os_str().is_empty() || !path.components().all(|c| matches!(c, Component::Normal(_))) {
        bail!("{p:?}: want a relative path inside the project");
    }
    Ok(path)
}

/// Write via temp file + rename so readers never see a half-written file.
fn write_atomic(path: &Path, fill: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    static N: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().context("no file name")?.to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let res = fill(&tmp).and_then(|_| Ok(fs::rename(&tmp, path)?));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("write {}", path.display()))
}

pub fn key(step: &Step, inputs: &[(String, String)], dep_keys: &[String]) -> String {
    let mut h = Sha256::new();
    // Length-prefixed fields so ("ab","c") and ("a","bc") hash differently.
    let mut field = |s: &str| {
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    field("forge-build-v3");
    field(&step.cmd);
    for (k, v) in &step.env {
        field(k);
        field(v);
    }
    field("inputs");
    for (path, sha) in inputs {
        field(path);
        field(sha);
    }
    field("outputs");
    step.outputs.iter().for_each(|o| field(o));
    field("deps");
    dep_keys.iter().for_each(|k| field(k));
    hex(&h.finalize())
}

fn has_wild(s: &str) -> bool {
    s.contains(['*', '?'])
}

pub fn glob_match(p: &[&str], s: &[&str]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some((&"**", rest)) => (0..=s.len()).any(|i| glob_match(rest, &s[i..])),
        Some((seg, rest)) => !s.is_empty() && seg_match(seg.as_bytes(), s[0].as_bytes()) && glob_match(rest, &s[1..]),
    }
}

fn seg_match(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => seg_match(&p[1..], s) || (!s.is_empty() && seg_match(p, &s[1..])),
        (Some(b'?'), Some(_)) => seg_match(&p[1..], &s[1..]),
        (Some(a), Some(b)) => a == b && seg_match(&p[1..], &s[1..]),
        _ => false,
    }
}

/// Files and links under `root/rel` as '/'-separated paths, without what the globs in `skip` match (what builds write)
/// and, unless `hidden`, without hidden dirs.
fn walk(root: &Path, rel: &str, hidden: bool, skip: &[String], out: &mut Vec<String>) -> Result<()> {
    let dir = root.join(rel);
    let entries = match fs::read_dir(&dir) {
        // Gone meanwhile, or a container's data: what we can't read, a step can't either.
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied) => return Ok(()),
        r => r.with_context(|| format!("read {}", dir.display()))?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        let segs: Vec<&str> = child.split('/').collect();
        if skip.iter().any(|s| glob_match(&s.split('/').collect::<Vec<_>>(), &segs)) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if hidden || !name.starts_with('.') {
                walk(root, &child, hidden, skip, out)?;
            }
        } else if kind.is_file() || kind.is_symlink() {
            out.push(child);
        }
    }
    Ok(())
}

/// Every output entry under `rel` (a file, a symlink, or a directory and what is in it).
fn collect_outputs(root: &Path, rel: &str, out: &mut Vec<String>) -> Result<()> {
    let meta = fs::symlink_metadata(root.join(rel)).with_context(|| format!("output {rel} missing"))?;
    out.push(rel.to_string());
    if !meta.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(root.join(rel))? {
        collect_outputs(root, &format!("{rel}/{}", entry?.file_name().to_string_lossy()), out)?;
    }
    Ok(())
}

/// The target of a link that leads to a directory or nowhere: there the link itself is the input, not a file behind it.
// shortcut: what such a link to a directory outside the project leads to isn't hashed, follow it if projects depend on that.
fn bare_link(path: &Path) -> Option<String> {
    if fs::metadata(path).is_ok_and(|m| !m.is_dir()) {
        return None;
    }
    fs::read_link(path).ok().map(|t| t.to_string_lossy().into_owned())
}

fn mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777;
    #[cfg(not(unix))]
    return if meta.is_dir() { 0o755 } else { 0o644 };
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    return fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode));
    #[cfg(not(unix))]
    return { let _ = (path, mode); Ok(()) };
}

/// A manifest line's kind, mode, hash and path.
fn entry(line: &str) -> Option<(char, u32, &str, &str)> {
    let mut f = line.splitn(3, ' ');
    let (kind, sha, rel) = (f.next()?, f.next()?, f.next()?);
    let letter = kind.chars().next()?;
    let mode = if kind == "l" { 0 } else { u32::from_str_radix(&kind[letter.len_utf8()..], 8).ok()? };
    (matches!(letter, 'f' | 'd' | 'l') && mode <= 0o7777 && (letter == 'd' || is_digest(sha))).then_some((letter, mode, sha, rel))
}

/// The blobs a manifest needs, with the paths they are for.
fn blobs(manifest: &str) -> impl Iterator<Item = (&str, &str)> {
    manifest.lines().filter_map(entry).filter(|e| e.0 != 'd').map(|e| (e.2, e.3))
}

/// A manifest from another machine, without its setuid and setgid bits: nobody there may give this user's rights away.
pub fn no_setuid(manifest: &str) -> String {
    let line = |l: &str| match entry(l) {
        Some((kind @ ('f' | 'd'), mode, sha, rel)) => format!("{kind}{:o} {sha} {rel}\n", mode & if kind == 'd' { 0o1777 } else { 0o777 }),
        _ => format!("{l}\n"),
    };
    manifest.split_inclusive('\n').map(|l| l.strip_suffix('\n').map_or_else(|| l.into(), line)).collect()
}

impl Cache {
    pub fn open(dir: &Path, root: &Path) -> Result<Cache> {
        for sub in ["cas", "ac", "stats"] {
            fs::create_dir_all(dir.join(sub)).with_context(|| format!("create {}", dir.join(sub).display()))?;
        }
        let stats_file = dir.join("stats").join(hex(&Sha256::digest(root.as_os_str().as_encoded_bytes())));
        let mut stats = HashMap::new();
        for line in fs::read_to_string(&stats_file).unwrap_or_default().lines() {
            let mut f = line.splitn(4, ' ');
            if let (Some(sha), Some(size), Some(mtime), Some(path)) = (f.next(), f.next(), f.next(), f.next())
                && let (Ok(size), Ok(mtime)) = (size.parse(), mtime.parse())
            {
                stats.insert(path.to_string(), (size, mtime, sha.to_string()));
            }
        }
        Ok(Cache { dir: dir.to_path_buf(), root: root.to_path_buf(), stats_file, stats: Mutex::new(stats) })
    }

    pub fn save_stats(&self) -> Result<()> {
        let text: String = self.stats.lock().unwrap().iter().map(|(p, (size, mtime, sha))| format!("{sha} {size} {mtime} {p}\n")).collect();
        write_atomic(&self.stats_file, |tmp| Ok(fs::write(tmp, text)?))
    }

    /// sha256 of a project file; reuses the last hash while size and mtime are unchanged.
    // shortcut: a same-size edit within the filesystem's mtime granularity right after a build is missed, upgrade to ctime/inode checks if that bites.
    pub fn hash(&self, rel: &str) -> Result<String> {
        let path = self.root.join(rel);
        let meta = fs::metadata(&path).with_context(|| format!("stat {}", path.display()))?;
        let mtime = meta.modified()?.duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        if let Some((size, m, sha)) = self.stats.lock().unwrap().get(rel)
            && (*size, *m) == (meta.len(), mtime)
        {
            return Ok(sha.clone());
        }
        let sha = hex(&Sha256::digest(fs::read(&path)?));
        self.stats.lock().unwrap().insert(rel.to_string(), (meta.len(), mtime, sha.clone()));
        Ok(sha)
    }

    /// Expand input patterns (files, dirs, `*`/`?`/`**` globs) to sorted (path, sha256) pairs.
    /// Hidden directories only match a pattern that names them, such as `.cargo` or `**/.*/**`.
    pub fn inputs(&self, patterns: &[String], skip: &[String]) -> Result<Vec<(String, String)>> {
        let mut files = Vec::new();
        for pat in patterns {
            let pat = pat.trim_start_matches("./");
            if !has_wild(pat) {
                let path = self.root.join(pat);
                if path.is_dir() {
                    walk(&self.root, pat, false, skip, &mut files)?;
                } else if path.symlink_metadata().is_ok() {
                    files.push(pat.to_string());
                } else {
                    bail!("input {pat} does not exist");
                }
                continue;
            }
            let segs: Vec<&str> = pat.split('/').collect();
            let (fixed, wild) = segs.split_at(segs.iter().take_while(|s| !has_wild(s)).count());
            let prefix = fixed.join("/");
            if !self.root.join(&prefix).is_dir() {
                continue; // a glob may match nothing
            }
            let mut found = Vec::new();
            walk(&self.root, &prefix, wild.iter().any(|s| s.starts_with('.')), skip, &mut found)?;
            files.extend(found.into_iter().filter(|f| glob_match(&segs, &f.split('/').collect::<Vec<_>>())));
        }
        files.sort();
        files.dedup();
        let sha = |f: &str| bare_link(&self.root.join(f)).map_or_else(|| self.hash(f), |target| Ok(hex(&Sha256::digest(target))));
        files.into_iter().filter_map(|f| match sha(&f) {
            Ok(sha) => Some(Ok((f, sha))),
            // As in `walk`.
            Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::PermissionDenied)) => None,
            Err(e) => Some(Err(e)),
        }).collect()
    }

    fn blob(&self, sha: &str) -> PathBuf {
        self.dir.join("cas").join(sha)
    }

    fn manifest_path(&self, key: &str) -> PathBuf {
        self.dir.join("ac").join(key)
    }

    pub fn lookup(&self, key: &str) -> Option<String> {
        fs::read_to_string(self.manifest_path(key)).ok()
    }

    /// Copy a finished step's outputs into the CAS and record its manifest under `key`.
    pub fn store(&self, key: &str, outputs: &[String]) -> Result<String> {
        let mut entries = Vec::new();
        for o in outputs {
            collect_outputs(&self.root, o.trim_start_matches("./").trim_end_matches('/'), &mut entries)?;
        }
        let mut manifest = String::new();
        for rel in entries {
            let path = self.root.join(&rel);
            let meta = fs::symlink_metadata(&path)?;
            let (kind, sha) = if meta.is_dir() {
                (format!("d{:o}", mode(&meta)), "-".into())
            } else if meta.is_symlink() {
                let target = fs::read_link(&path)?.to_string_lossy().into_owned();
                let sha = hex(&Sha256::digest(target.as_bytes()));
                self.put_blob(&sha, target.as_bytes())?;
                ("l".into(), sha)
            } else {
                let sha = self.hash(&rel)?;
                if !self.blob(&sha).exists() {
                    write_atomic(&self.blob(&sha), |tmp| Ok(fs::copy(&path, tmp).map(|_| ())?))?;
                }
                (format!("f{:o}", mode(&meta)), sha)
            };
            manifest.push_str(&format!("{kind} {sha} {rel}\n"));
        }
        write_atomic(&self.manifest_path(key), |tmp| Ok(fs::write(tmp, &manifest)?))?;
        Ok(manifest)
    }

    fn put_blob(&self, sha: &str, data: &[u8]) -> Result<()> {
        if self.blob(sha).exists() {
            return Ok(());
        }
        write_atomic(&self.blob(sha), |tmp| Ok(fs::write(tmp, data)?))
    }

    /// A blob's content. One that is damaged goes, so that whoever makes it next stores it again.
    fn read_blob(&self, sha: &str) -> Result<Vec<u8>> {
        let path = self.blob(sha);
        let data = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        if hex(&Sha256::digest(&data)) != sha {
            let _ = fs::remove_file(&path);
            bail!("{} is damaged", path.display());
        }
        Ok(data)
    }

    /// Write a manifest's entries back into the project, skipping ones that already match.
    // shortcut: stale extra files inside an output dir are left in place, upgrade to pruning output dirs once nothing else writes there.
    pub fn restore(&self, manifest: &str, outputs: &[String]) -> Result<()> {
        let allowed: Vec<PathBuf> = outputs.iter().map(|o| safe_rel(o)).collect::<Result<_>>()?;
        let mut missing = allowed.clone();
        let mut dirs = vec![];
        for line in manifest.split_inclusive('\n') {
            let line = line.strip_suffix('\n').context("the manifest is cut off")?;
            let (kind, want, sha, rel) = entry(line).with_context(|| format!("bad manifest line {line:?}"))?;
            let relp = safe_rel(rel)?;
            // Guards against a poisoned (remote) manifest writing outside the step's outputs.
            if !allowed.iter().any(|a| relp.starts_with(a)) {
                bail!("manifest path {rel} is not under the step's outputs");
            }
            missing.retain(|o| *o != relp);
            self.no_symlink_parents(&relp)?;
            let path = self.root.join(&relp);
            fs::create_dir_all(path.parent().unwrap_or(&self.root))?;
            let current = fs::symlink_metadata(&path).ok();
            match kind {
                'd' => {
                    // Not through a link: the mode would go to a directory elsewhere.
                    let now = match current {
                        Some(m) if m.is_dir() => mode(&m),
                        other => {
                            if other.is_some() {
                                fs::remove_file(&path)?;
                            }
                            fs::create_dir(&path)?;
                            mode(&fs::symlink_metadata(&path)?)
                        }
                    };
                    if now & 0o700 != 0o700 {
                        set_mode(&path, now | 0o700)?; // until what is in it has been written
                    }
                    dirs.push((path, want));
                }
                'l' => {
                    // May lead anywhere, as the step's did: nothing here follows it.
                    let target = String::from_utf8(self.read_blob(sha)?)?;
                    if fs::read_link(&path).is_ok_and(|t| t == Path::new(&target)) {
                        continue;
                    }
                    #[cfg(unix)]
                    write_atomic(&path, |tmp| Ok(std::os::unix::fs::symlink(&target, tmp)?))?;
                    // shortcut: symlink outputs are not restored on Windows (needs a privilege), upgrade when a Windows adapter needs them.
                    #[cfg(not(unix))]
                    bail!("cannot restore symlink {rel} on this OS");
                }
                _ => {
                    if current.is_some_and(|m| m.is_file() && mode(&m) == want) && self.hash(rel).is_ok_and(|h| h == sha) {
                        continue;
                    }
                    let data = self.read_blob(sha)?;
                    write_atomic(&path, |tmp| {
                        fs::write(tmp, data)?;
                        Ok(set_mode(tmp, want)?)
                    })?;
                }
            }
        }
        if let Some(o) = missing.first() {
            bail!("the manifest lacks the output {}", o.display());
        }
        for (path, want) in dirs.iter().rev() {
            if mode(&fs::symlink_metadata(path)?) != *want {
                set_mode(path, *want)?;
            }
        }
        Ok(())
    }

    fn no_symlink_parents(&self, rel: &Path) -> Result<()> {
        let mut p = self.root.clone();
        for c in rel.parent().into_iter().flat_map(|p| p.components()) {
            p.push(c);
            if fs::symlink_metadata(&p).is_ok_and(|m| m.is_symlink()) {
                bail!("refusing to restore through symlink {}", p.display());
            }
        }
        Ok(())
    }

    /// Fetch `ac/<key>` and its blobs from the remote into the local cache. None = remote miss.
    pub fn pull(&self, remote: &Remote, key: &str) -> Option<String> {
        let manifest = no_setuid(&String::from_utf8(remote.get(&format!("ac/{key}"))?).ok()?);
        for (sha, _) in blobs(&manifest) {
            if self.blob(sha).exists() {
                continue;
            }
            let data = remote.get(&format!("cas/{sha}"))?;
            if hex(&Sha256::digest(&data)) != sha {
                eprintln!("warning: remote cache blob {sha} is corrupt, building locally");
                return None;
            }
            self.put_blob(sha, &data).ok()?;
        }
        write_atomic(&self.manifest_path(key), |tmp| Ok(fs::write(tmp, &manifest)?)).ok()?;
        Some(manifest)
    }

    /// A remote step's input tree in manifest form: the step's input files, then the outputs of `dep_keys` (already in the local cache).
    pub fn input_tree(&self, inputs: &[(String, String)], dep_keys: &[String]) -> Result<String> {
        let mut tree = String::new();
        for (rel, sha) in inputs {
            let path = self.root.join(rel);
            let kind = if let Some(target) = bare_link(&path) {
                self.put_blob(sha, target.as_bytes())?;
                "l".into()
            } else {
                format!("f{:o}", mode(&fs::metadata(&path)?))
            };
            tree.push_str(&format!("{kind} {sha} {rel}\n"));
        }
        for k in dep_keys {
            tree.push_str(&self.lookup(k).with_context(|| format!("dependency {k} not in the local cache"))?);
        }
        Ok(tree)
    }

    /// Upload the tree's blobs the remote lacks. false = the remote is down or a file changed.
    pub fn upload(&self, remote: &Remote, tree: &str) -> bool {
        blobs(tree).all(|(sha, rel)| {
            let path = format!("cas/{sha}");
            remote.has(&path) || self.read_blob(sha).or_else(|_| Ok::<_, io::Error>(fs::read(self.root.join(rel))?)).is_ok_and(|d| remote.put(&path, &d))
        })
    }

    pub fn push(&self, remote: &Remote, key: &str, manifest: &str) {
        for (sha, _) in blobs(manifest) {
            match self.read_blob(sha) {
                Ok(data) if remote.put(&format!("cas/{sha}"), &data) => {}
                _ => return, // remote is down or a blob vanished: don't publish a manifest with holes
            }
        }
        remote.put(&format!("ac/{key}"), manifest.as_bytes());
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn globs() {
        let m = |p: &str, s: &str| glob_match(&p.split('/').collect::<Vec<_>>(), &s.split('/').collect::<Vec<_>>());
        assert!(m("src/**/*.rs", "src/main.rs"));
        assert!(m("src/**/*.rs", "src/a/b/c.rs"));
        assert!(!m("src/**/*.rs", "src/a/b/c.rsx"));
        assert!(m("**", "a/b"));
        assert!(m("a?c/*", "abc/x"));
        assert!(!m("*.go", "sub/x.go"));
    }

    #[test]
    fn key_is_stable_and_sensitive() {
        let step = Step { cmd: "make".into(), outputs: vec!["out".into()], ..Default::default() };
        let inputs = vec![("a.c".to_string(), "11".to_string())];
        let k = key(&step, &inputs, &["dep".into()]);
        assert_eq!(k, key(&step.clone(), &inputs.clone(), &["dep".into()]), "same inputs, same key");
        assert_eq!(k.len(), 64);
        assert_ne!(k, key(&Step { cmd: "make all".into(), ..step.clone() }, &inputs, &["dep".into()]));
        assert_ne!(k, key(&step, &[("a.c".into(), "12".into())], &["dep".into()]));
        assert_ne!(k, key(&step, &inputs, &["dep2".into()]));
        let mut env = step.clone();
        env.env.insert("CC".into(), "clang".into());
        assert_ne!(k, key(&env, &inputs, &["dep".into()]));
    }

    #[test]
    fn hashing_skips_unchanged_files_and_sees_edits() {
        let d = tmpdir("hash");
        let root = d.join("proj");
        fs::create_dir_all(root.join("src/sub")).unwrap();
        fs::write(root.join("src/a.rs"), "a").unwrap();
        fs::write(root.join("src/sub/b.rs"), "b").unwrap();
        fs::write(root.join("src/c.txt"), "c").unwrap();
        let cache = Cache::open(&d.join("cache"), &root).unwrap();
        let ins = cache.inputs(&["src/**/*.rs".into()], &[]).unwrap();
        assert_eq!(ins.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(), ["src/a.rs", "src/sub/b.rs"]);
        // Poison the stat entry: an unchanged size+mtime must return it without rehashing.
        cache.stats.lock().unwrap().get_mut("src/a.rs").unwrap().2 = "poisoned".into();
        assert_eq!(cache.hash("src/a.rs").unwrap(), "poisoned");
        fs::write(root.join("src/a.rs"), "changed").unwrap(); // size changes, so it is rehashed
        assert_ne!(cache.hash("src/a.rs").unwrap(), "poisoned");
        assert!(cache.inputs(&["missing.txt".into()], &[]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn globs_take_links_and_hidden_dirs_but_not_what_builds_write() {
        use std::os::unix::fs::symlink;
        let d = tmpdir("walk");
        let root = d.join("proj");
        for f in ["a/real", ".cargo/config.toml", ".git/HEAD", "sub/.well-known/x", "target/out", "made"] {
            fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            fs::write(root.join(f), "1").unwrap();
        }
        symlink("a", root.join("dir")).unwrap();
        symlink("nowhere", root.join("dangling")).unwrap();
        nix::unistd::mkfifo(&root.join("fifo"), nix::sys::stat::Mode::S_IRWXU).unwrap(); // reading it would hang
        let cache = Cache::open(&d.join("cache"), &root).unwrap();
        let skip = ["target", "made", "**/.git"].map(String::from);
        let find = |p: &[&str]| cache.inputs(&p.iter().map(|p| p.to_string()).collect::<Vec<_>>(), &skip).unwrap();
        let names = |v: &[(String, String)]| v.iter().map(|f| f.0.clone()).collect::<Vec<_>>().join(" ");
        assert_eq!(names(&find(&["**"])), "a/real dangling dir");
        let all = find(&["**", "**/.*/**"]);
        assert_eq!(names(&all), ".cargo/config.toml a/real dangling dir sub/.well-known/x");
        // A worker gets the links as links.
        let tree = cache.input_tree(&all, &[]).unwrap();
        assert!(tree.contains(&format!("l {} dir\n", hex(&Sha256::digest("a")))), "{tree}");
        fs::remove_file(root.join("dir")).unwrap();
        symlink("sub", root.join("dir")).unwrap();
        assert_ne!(find(&["**", "**/.*/**"]), all, "a link that leads elsewhere is a change");
    }

    #[test]
    fn restore_refuses_paths_outside_outputs() {
        let d = tmpdir("restore");
        let root = d.join("proj");
        fs::create_dir_all(&root).unwrap();
        let cache = Cache::open(&d.join("cache"), &root).unwrap();
        let ab = hex(&Sha256::digest(b"x"));
        cache.put_blob(&ab, b"x").unwrap();
        assert!(cache.restore(&format!("f644 {ab} ../evil\n"), &["out".into()]).is_err());
        assert!(cache.restore(&format!("f644 {ab} other/file\n"), &["out".into()]).is_err());
        assert!(cache.restore("f644 ../../etc/passwd out/file\n", &["out".into()]).is_err(), "digest is a file name");
        cache.restore(&format!("d755 - out\nf644 {ab} out/file\n"), &["out".into()]).unwrap();
        assert_eq!(fs::read(root.join("out/file")).unwrap(), b"x");
    }

    /// A project with an `out` directory, and its cache.
    #[cfg(unix)]
    fn project(name: &str) -> (PathBuf, PathBuf, Cache) {
        let d = tmpdir(name);
        let root = d.join("proj");
        fs::create_dir_all(root.join("out")).unwrap();
        let cache = Cache::open(&d.join("cache"), &root).unwrap();
        (d, root, cache)
    }

    #[cfg(unix)]
    #[test]
    fn restore_gives_back_modes_directories_and_links() {
        let (_, root, cache) = project("restore-modes");
        let modes = [("out/empty", 0o1777), ("out/closed", 0o555), ("out/key", 0o600), ("out/closed/tool", 0o4755), ("out", 0o750)];
        fs::create_dir(root.join("out/empty")).unwrap();
        fs::create_dir(root.join("out/closed")).unwrap();
        fs::write(root.join("out/key"), "k").unwrap();
        fs::write(root.join("out/closed/tool"), "t").unwrap();
        std::os::unix::fs::symlink("/bin/busybox", root.join("out/sh")).unwrap();
        let now = |p: &str| mode(&fs::symlink_metadata(root.join(p)).unwrap());
        modes.iter().for_each(|(p, m)| set_mode(&root.join(p), *m).unwrap());
        let out = ["out".to_string()];
        let manifest = cache.store("k", &out).unwrap();

        let restored = |manifest: &str| {
            cache.restore(manifest, &out).unwrap();
            assert_eq!(fs::read_link(root.join("out/sh")).unwrap(), Path::new("/bin/busybox"));
            assert_eq!(fs::read(root.join("out/closed/tool")).unwrap(), b"t");
            modes.map(|(p, _)| now(p))
        };
        assert_eq!(restored(&manifest), modes.map(|m| m.1), "over what is there");
        set_mode(&root.join("out/closed"), 0o700).unwrap();
        fs::remove_dir_all(root.join("out")).unwrap();
        assert_eq!(restored(&manifest), modes.map(|m| m.1), "from nothing");
        // From another machine no file comes setuid.
        assert_eq!(restored(&no_setuid(&manifest)), [0o1777, 0o555, 0o600, 0o755, 0o750]);
        set_mode(&root.join("out/closed"), 0o700).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn restore_does_not_follow_links() {
        let (d, root, cache) = project("restore-links");
        let out = ["out".to_string()];
        let victim = d.join("victim");
        fs::create_dir(&victim).unwrap();
        set_mode(&victim, 0o700).unwrap();
        let (target, x) = (victim.to_str().unwrap(), hex(&Sha256::digest(b"x")));
        let link = hex(&Sha256::digest(target));
        cache.put_blob(&link, target.as_bytes()).unwrap();
        cache.put_blob(&x, b"x").unwrap();
        let to_victim = format!("d755 - out\nl {link} out/a\n");
        assert!(cache.restore(&format!("{to_victim}f644 {x} out/a/f\n"), &out).is_err());
        assert!(cache.restore(&format!("{to_victim}d777 - out/a/d\n"), &out).is_err());
        cache.restore(&format!("{to_victim}d777 - out/a\n"), &out).unwrap();
        assert!(fs::symlink_metadata(root.join("out/a")).unwrap().is_dir());
        assert_eq!((mode(&fs::metadata(&victim).unwrap()), fs::read_dir(&victim).unwrap().count()), (0o700, 0));
    }

    #[cfg(unix)]
    #[test]
    fn restore_refuses_damaged_entries() {
        let (_, root, cache) = project("restore-damage");
        let out = ["out".to_string()];
        fs::write(root.join("out/f"), "good").unwrap();
        let manifest = cache.store("k", &out).unwrap();
        for m in ["", &manifest[..manifest.len() - 1], manifest.lines().last().unwrap(), "f644 out/f\n"] {
            assert!(cache.restore(m, &out).is_err(), "{m:?}");
        }
        let blob = cache.blob(&hex(&Sha256::digest(b"good")));
        fs::write(&blob, "evil").unwrap();
        fs::remove_file(root.join("out/f")).unwrap();
        assert!(cache.restore(&manifest, &out).is_err());
        assert!(!root.join("out/f").exists() && !blob.exists());
    }
}
