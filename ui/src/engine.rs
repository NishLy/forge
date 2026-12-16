//! Which Linux engine the commands use on Windows: forge's own VM, or WSL.

#[cfg(windows)]
use crate::{vm, wsl};
use anyhow::{Context, Result, bail};
use std::{env, fs, path::PathBuf};

/// Where forge keeps its files on Windows.
pub fn dir() -> Result<PathBuf> {
    Ok(PathBuf::from(env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?).join("forge"))
}

/// `vm` or `wsl`: FORGE_ENGINE, else the choice made in the app, else our VM.
pub fn choice() -> String {
    let chosen = || fs::read_to_string(dir().ok()?.join("engine")).ok();
    let e = env::var("FORGE_ENGINE").ok().or_else(chosen).unwrap_or_default();
    if e.trim() == "wsl" { "wsl" } else { "vm" }.into()
}

pub fn choose(engine: &str) -> Result<()> {
    let dir = dir()?;
    fs::create_dir_all(&dir)?;
    Ok(fs::write(dir.join("engine"), engine)?)
}

/// Runs this process's command line with the Linux forge; its exit code.
#[cfg(windows)]
pub fn run() -> Result<i32> {
    let args = env::args_os().skip(1).map(|a| a.into_string().map_err(|a| anyhow::anyhow!("{a:?}: not valid Unicode")));
    let args = linux_args(args.collect::<Result<_>>()?, |p| std::path::Path::new(p).exists());
    let cwd = env::current_dir().context("the current folder")?;
    let cwd = linux_cwd(&cwd.to_string_lossy(), |root| {
        let root: Vec<u16> = root.encode_utf16().chain([0]).collect();
        unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) }
    })?;
    if choice() == "wsl" { wsl::run(args) } else { vm::run(args, cwd) }
}

/// The folder that commands run in, as the engine sees it. One that the engine can't see is refused: it would run in
/// a folder of its own instead, and `-v .:/x` would mount that. `kind` is GetDriveTypeW.
fn linux_cwd(cwd: &str, kind: impl Fn(&str) -> u32) -> Result<String> {
    let cwd = cwd.strip_prefix(r"\\?\").filter(|c| is_drive(c)).unwrap_or(cwd);
    let what = match is_drive(cwd).then(|| kind(&format!(r"{}:\", &cwd[..1]))) {
        None | Some(4) => "a network folder",
        Some(2) => "a removable disk",
        Some(5) => "a CD or DVD",
        Some(_) => return Ok(linux_path(cwd)),
    };
    bail!("{cwd} is on {what}, which Linux containers can't reach. Run forge in a folder on a disk of this PC, such as C:")
}

fn is_drive(p: &str) -> bool {
    matches!(p.as_bytes(), [d, b':', b'\\' | b'/', ..] if d.is_ascii_alphabetic())
}

/// `C:\a` as the engine sees it; other paths stay.
pub fn linux_path(p: &str) -> String {
    if is_drive(p) { format!("/mnt/{}{}", p[..1].to_lowercase(), p[2..].replace('\\', "/")) } else { p.into() }
}

/// Windows paths as the engine sees them. What follows `--` is for the container, except in `build -- DIR`.
fn linux_args(mut args: Vec<String>, exists: impl Fn(&str) -> bool) -> Vec<String> {
    let end = args.iter().position(|a| a == "--").filter(|_| args[0] != "build").unwrap_or(args.len());
    for a in &mut args[..end] {
        let at = if a.starts_with("--") { a.find('=').map_or(0, |i| i + 1) } else { 0 };
        let v = &a[at..];
        if is_drive(v) {
            *a = format!("{}{}", &a[..at], linux_path(v));
        } else if v.contains('\\') && (v.starts_with(r".\") || v.starts_with(r"..\") || exists(v)) {
            *a = format!("{}{}", &a[..at], v.replace('\\', "/"));
        }
    }
    args
}

#[cfg(test)]
mod tests {
    #[test]
    fn refuses_folders_that_linux_cannot_reach() {
        let at = |cwd: &str, kind: u32| super::linux_cwd(cwd, |root| if root == r"Z:\" { kind } else { 3 }).map_err(|e| e.to_string());
        assert_eq!(at(r"C:\a b\c", 4).unwrap(), "/mnt/c/a b/c");
        assert_eq!(at(r"\\?\C:\a", 4).unwrap(), "/mnt/c/a");
        assert_eq!(at(r"Z:\app", 3).unwrap(), "/mnt/z/app");
        for (cwd, kind, what) in [(r"Z:\app", 4, "network"), (r"Z:\app", 2, "removable"), (r"\\server\share\app", 3, "network"), (r"\\?\UNC\server\share", 3, "network")] {
            let e = at(cwd, kind).unwrap_err();
            assert!(e.contains(cwd) && e.contains(what), "{e}");
        }
    }

    #[test]
    fn translates_paths() {
        let t = |args: &[&str]| super::linux_args(args.iter().map(|s| s.to_string()).collect(), |p| p == r"sub\forge.toml").join(" ");
        assert_eq!(t(&["run", "-v", r"C:\a b\c:/data:ro", "alpine", "--", r"C:\x"]), r"run -v /mnt/c/a b/c:/data:ro alpine -- C:\x");
        assert_eq!(t(&["up", r"--file=D:/p\forge.toml"]), "up --file=/mnt/d/p/forge.toml");
        assert_eq!(t(&["up", "-f", r"sub\forge.toml"]), "up -f sub/forge.toml");
        assert_eq!(t(&["build", "--tag=x", "--", r"C:\app"]), "build --tag=x -- /mnt/c/app");
        assert_eq!(t(&["run", "-e", r"A=b\c", "-p", "80:80", "ghcr.io/a/b:c"]), r"run -e A=b\c -p 80:80 ghcr.io/a/b:c");
        assert_eq!(t(&["build", r".\app"]), "build ./app");
    }
}
