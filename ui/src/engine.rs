//! Which Linux engine the commands use on Windows: forge's own VM, or WSL.

use crate::{vm, wsl};
use anyhow::{Context, Result};
use std::{env, fs, path::{Path, PathBuf}};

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
pub fn run() -> Result<i32> {
    let args = env::args_os().skip(1).map(|a| a.into_string().map_err(|a| anyhow::anyhow!("{a:?}: not valid Unicode")));
    let args = linux_args(args.collect::<Result<_>>()?, |p| Path::new(p).exists());
    if choice() == "wsl" { wsl::run(args) } else { vm::run(args) }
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
