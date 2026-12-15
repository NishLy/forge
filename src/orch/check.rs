//! Finds a command or volume that can't work before a container starts, instead of in a crash loop after.

use super::named_volume;
use crate::build::step::resolve_in;
use crate::image;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// What a container runs: its image's files and settings, with the service's on top.
pub struct Runs {
    rootfs: PathBuf,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    env: Vec<String>,
    workdir: String,
}

impl Runs {
    /// `target`: an image, pulled if it isn't here, or a rootfs directory relative to `base`.
    pub fn new(base: &Path, target: &str, cmd: &[String], env: Vec<String>) -> Result<Runs> {
        let dir = base.join(target);
        if dir.is_dir() {
            return Ok(Runs { rootfs: dir, entrypoint: vec![], cmd: cmd.to_vec(), env, workdir: "/".into() });
        }
        let i = image::get(target, false)?;
        let cmd = if cmd.is_empty() { i.cmd } else { cmd.to_vec() };
        Ok(Runs { rootfs: i.rootfs, entrypoint: i.entrypoint, cmd, env: [i.env, env].concat(), workdir: i.workdir })
    }

    /// Checks `volumes` (services-file syntax, host paths relative to `base`) and the command.
    pub fn check(&self, base: &Path, volumes: &[String]) -> Result<()> {
        let mut mounts: Vec<Mount> = vec![];
        for v in volumes {
            let m = Mount::parse(base, v)?;
            if mounts.iter().any(|o| o.ctr == m.ctr) {
                bail!("volume {v:?}: {} is already used by another volume", m.ctr.display());
            }
            if !mounts.iter().any(|o| m.ctr.starts_with(&o.ctr)) {
                self.mountable(&m).with_context(|| format!("volume {v:?}"))?;
            }
            mounts.push(m);
        }
        self.command(&mounts)
    }

    /// The places where starting the container would refuse to mount.
    fn mountable(&self, m: &Mount) -> Result<()> {
        let is_dir = m.host.as_ref().is_none_or(|h| h.is_dir());
        let mut at = self.rootfs.clone();
        let parts: Vec<_> = m.ctr.components().skip(1).collect();
        for (i, part) in parts.iter().enumerate() {
            at.push(part);
            // Missing is created; what we may not look at is left to the start.
            let Ok(meta) = at.symlink_metadata() else { return Ok(()) };
            let shown = || Path::new("/").join(at.strip_prefix(&self.rootfs).unwrap_or(&at));
            if meta.is_symlink() {
                let to = fs::read_link(&at).unwrap_or_default();
                bail!("{} is a symlink to {} in the image; use the real path", shown().display(), to.display());
            }
            let last = i + 1 == parts.len();
            if meta.is_dir() != (is_dir || !last) {
                let (here, there) = if meta.is_dir() { ("directory", "file") } else { ("file", "directory") };
                bail!("{} is a {here} in the image, so a {there} can't go there", shown().display());
            }
        }
        Ok(())
    }

    fn command(&self, mounts: &[Mount]) -> Result<()> {
        let Some(program) = self.entrypoint.first().or(self.cmd.first()) else {
            bail!("no command: the image has none, so give one");
        };
        let path = self.env.iter().rev().find_map(|e| e.strip_prefix("PATH=")).unwrap_or(PATH);
        let dirs: Vec<&str> = if program.contains('/') { vec![""] } else { path.split(':').collect() };
        let mut found = None;
        for d in &dirs {
            let p = Path::new("/").join(&self.workdir).join(d).join(program);
            match self.file(&p, mounts) {
                Ok(Some(m)) if m.is_file() && m.permissions().mode() & 0o111 != 0 => return Ok(()),
                Ok(Some(m)) => found = Some((p, m.is_dir())),
                Ok(None) => return Ok(()),
                Err(_) => {}
            }
        }
        match found {
            Some((p, true)) => bail!("command {program:?}: {} is a directory", p.display()),
            Some((p, false)) => bail!("command {program:?}: {} is not executable", p.display()),
            None if program.contains(' ') => bail!("command {program:?}: no program has that name; give the program and its arguments as separate words"),
            None if program.contains('/') => bail!("command {program:?}: no such file in the image or its volumes"),
            None => bail!("command {program:?} is not in the image (looked in {path})"),
        }
    }

    /// The file at a container path; None if only the running container can tell.
    fn file(&self, p: &Path, mounts: &[Mount]) -> std::io::Result<Option<fs::Metadata>> {
        let unknown = |e: std::io::Error| if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) { Err(e) } else { Ok(None) };
        let mount = |p: &Path| mounts.iter().filter(|m| p.starts_with(&m.ctr)).max_by_key(|m| m.ctr.components().count());
        if let Some(m) = mount(p) {
            let (Some(host), Ok(rest)) = (&m.host, p.strip_prefix(&m.ctr)) else { return Ok(None) };
            // Joining an empty path would add a slash, which a file can't have.
            let host = if rest.as_os_str().is_empty() { host.clone() } else { host.join(rest) };
            // A symlink there points to somewhere in the container.
            return match host.metadata() {
                Err(_) if host.is_symlink() => Ok(None),
                r => r.map(Some).or_else(unknown),
            };
        }
        let Ok(real) = resolve_in(&self.rootfs, p) else { return Ok(None) };
        if real.strip_prefix(&self.rootfs).is_ok_and(|r| mount(&Path::new("/").join(r)).is_some()) {
            return Ok(None);
        }
        real.symlink_metadata().map(Some).or_else(unknown)
    }

    /// A shell or interpreter on its own waits for someone to type. Services have no terminal, so it ends at once.
    pub fn needs_terminal(&self) -> Option<String> {
        const ALONE: [&str; 14] = ["sh", "bash", "ash", "dash", "zsh", "fish", "node", "irb", "julia", "ghci", "jshell", "lua", "bun", "deno"];
        // Such an entrypoint only prepares things and runs the command.
        let wrapper = self.entrypoint.last().is_none_or(|e| e == "--" || e.ends_with("entrypoint.sh"));
        let argv: Vec<&String> = if wrapper && !self.cmd.is_empty() { self.cmd.iter().collect() } else { self.entrypoint.iter().chain(&self.cmd).collect() };
        let name = argv.first()?.rsplit('/').next()?;
        let python = name.strip_prefix("python").is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'));
        let alone = argv.len() == 1 && (python || ALONE.contains(&name));
        (alone || (name == "php" && argv.len() == 2 && argv[1] == "-a")).then(|| name.into())
    }
}

struct Mount {
    /// None: a named volume.
    host: Option<PathBuf>,
    ctr: PathBuf,
}

impl Mount {
    fn parse(base: &Path, v: &str) -> Result<Mount> {
        let want = || format!("volume {v:?}: want NAME:/path or HOST_PATH:/path, optionally with :ro");
        let rest = v.strip_suffix(":ro").or_else(|| v.strip_suffix(":rw")).unwrap_or(v);
        let (src, ctr) = rest.rsplit_once(':').with_context(want)?;
        if src.is_empty() || !ctr.starts_with('/') {
            bail!(want());
        }
        let ctr: PathBuf = Path::new(ctr).components().collect(); // without `//`, `.` and a last slash
        if ctr.components().any(|c| c == Component::ParentDir) || ctr == Path::new("/") {
            bail!("volume {v:?}: the container path can't be / or contain `..`");
        }
        let host = match named_volume(v)? {
            Some(_) => None,
            None => {
                let host = base.join(src);
                fs::metadata(&host).with_context(|| format!("volume {v:?}: host path {}", host.display()))?;
                Some(host)
            }
        };
        Ok(Mount { host, ctr })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn finds_commands_and_volumes_that_cannot_work() {
        let tmp = std::env::temp_dir().join(format!("forge-check-{}", std::process::id()));
        let root = tmp.join("root");
        for d in ["usr/bin", "etc", "srv", "run"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::create_dir_all(tmp.join("app")).unwrap();
        for (f, mode) in [("root/usr/bin/tool", 0o755), ("root/etc/conf", 0o644), ("app/start", 0o755), ("app/notes", 0o644)] {
            fs::write(tmp.join(f), "").unwrap();
            fs::set_permissions(tmp.join(f), fs::Permissions::from_mode(mode)).unwrap();
        }
        symlink("usr/bin", root.join("bin")).unwrap();
        symlink("/bin/tool", root.join("usr/bin/alias")).unwrap(); // absolute: the container's, not ours
        symlink("/run", root.join("srv/run")).unwrap();
        let check = |cmd: &[&str], volumes: &[&str]| {
            let own = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            Runs::new(&tmp, "root", &own(cmd), vec![]).unwrap().check(&tmp, &own(volumes)).map_err(|e| format!("{e:#}"))
        };
        for (cmd, volumes) in [
            (&["tool", "-x"][..], &["data:/data", "./app:/srv/app:ro", "app/notes:/etc/conf"][..]),
            (&["/bin/alias"], &[]),
            (&["/opt/start"], &["./app:/opt/"]),
            (&["./opt/start"], &["app/start:/opt/start:rw"]),
            (&["/data/unknown"], &["data:/data"]),
        ] {
            assert_eq!(check(cmd, volumes), Ok(()), "{cmd:?} {volumes:?}");
        }
        for (cmd, volumes, why) in [
            (&[][..], &[][..], "no command"),
            (&["tol"], &[], "not in the image"),
            (&["tool -x"], &[], "separate words"),
            (&["/etc/conf"], &[], "not executable"),
            (&["/etc"], &[], "is a directory"),
            (&["/opt/nope"], &["./app:/opt"], "no such file"),
            (&["tool"], &["/data"], "want NAME"),
            (&["tool"], &["data:srv"], "want NAME"),
            (&["tool"], &["data:/data:rx"], "want NAME"),
            (&["tool"], &["a b:/data"], "bad volume name"),
            (&["tool"], &["data:/"], "can't be /"),
            (&["tool"], &["data:/srv/../etc"], "`..`"),
            (&["tool"], &["./missing:/data"], "No such file"),
            (&["tool"], &["a:/data", "b:/data/"], "already used"),
            (&["tool"], &["data:/srv/run"], "symlink to /run"),
            (&["tool"], &["data:/etc/conf"], "is a file"),
            (&["tool"], &["app/notes:/etc"], "is a directory"),
        ] {
            let e = check(cmd, volumes).unwrap_err();
            assert!(e.contains(why), "{cmd:?} {volumes:?}: {e}");
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn knows_commands_that_need_a_terminal() {
        let needs = |entrypoint: &[&str], cmd: &[&str]| {
            let own = |s: &[&str]| s.iter().map(|s| s.to_string()).collect();
            Runs { rootfs: "/".into(), entrypoint: own(entrypoint), cmd: own(cmd), env: vec![], workdir: "/".into() }.needs_terminal()
        };
        assert_eq!(needs(&[], &["python3"]).as_deref(), Some("python3"));
        assert_eq!(needs(&["docker-entrypoint.sh"], &["node"]).as_deref(), Some("node"));
        assert!(needs(&["/bin/sh"], &[]).is_some() && needs(&[], &["php", "-a"]).is_some() && needs(&["tini", "--"], &["bash"]).is_some());
        assert!(needs(&[], &["python3", "app.py"]).is_none() && needs(&["docker-entrypoint.sh"], &["mariadbd"]).is_none());
        assert!(needs(&["mytool"], &["bash"]).is_none() && needs(&[], &["pythonista"]).is_none());
    }
}
