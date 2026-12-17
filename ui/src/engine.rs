//! Which Linux engine the commands use on Windows: WSL, or forge's own VM.

#[cfg(windows)]
use crate::{vm, wsl};
use anyhow::{Context, Result, bail};
use std::{env, fs, path::PathBuf};

/// Where forge keeps its files on Windows.
pub fn dir() -> Result<PathBuf> {
    Ok(PathBuf::from(env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?).join("forge"))
}

/// `vm` or `wsl`: FORGE_ENGINE, else the choice made in the app, else the default.
pub fn choice() -> &'static str {
    let dir = dir().ok();
    let chosen = dir.as_ref().and_then(|d| fs::read_to_string(d.join("engine")).ok());
    // In doubt there is one: its images and projects must not seem gone.
    let has_vm = dir.is_some_and(|d| d.join("vm").join("disk.vhdx").try_exists().unwrap_or(true));
    pick([env::var("FORGE_ENGINE").ok(), chosen], has_vm)
}

/// The first of `asked` that names an engine. Else WSL, as our VM needs a right that is close to an administrator's;
/// but who has a disk of the VM used it when it was the default, and keeps it.
fn pick(asked: [Option<String>; 2], has_vm: bool) -> &'static str {
    let asked = asked.iter().flatten().find_map(|e| ["vm", "wsl"].into_iter().find(|n| *n == e.trim()));
    asked.unwrap_or(if has_vm { "vm" } else { "wsl" })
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
    let vars = vars(&args, |k| env::var(k).ok().filter(|v| !v.is_empty()), |file| fs::read_to_string(file).ok());
    if choice() == "wsl" { wsl::run(args, vars) } else { vm::run(args, cwd, vars) }
}

/// The variables of this process that the engine gets: the login of a registry only for a command that pushes, as
/// forge uses it for nothing else, and for pulls the place of docker's file, not what is in it.
fn vars(args: &[String], get: impl Fn(&str) -> Option<String>, read: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    let mut names = vec!["TERM", "FORGE_REMOTE_TOKEN"];
    let command = args.first().map_or("", |a| a);
    if command == "push" || command == "k8s" && args.iter().any(|a| a == "--push" || a.starts_with("--push=")) {
        names.extend(["FORGE_REGISTRY_USER", "FORGE_REGISTRY_PASSWORD"]);
    }
    let mut vars: Vec<_> = names.into_iter().filter_map(|k| Some((k, get(k)?))).collect();
    // The engine has a home of its own, so it doesn't find the file by itself. Without a login in it, one there counts.
    let docker = get("DOCKER_CONFIG").or_else(|| Some(format!(r"{}\.docker", get("USERPROFILE")?)));
    if let Some(dir) = docker.filter(|d| is_drive(d) && read(&format!(r"{d}\config.json")).is_some_and(|c| has_login(&c))) {
        vars.push(("DOCKER_CONFIG", linux_path(&dir)));
    }
    vars
}

/// Does this docker config.json hold a login itself? `credsStore` only says that Windows or Docker Desktop has it.
fn has_login(config: &str) -> bool {
    let config: serde_json::Value = serde_json::from_str(config).unwrap_or_default();
    config["auths"].as_object().is_some_and(|auths| auths.values().any(|a| a["auth"].as_str().is_some_and(|a| !a.is_empty())))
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
    fn the_vm_is_only_for_who_chose_or_has_it() {
        let pick = |env: Option<&str>, chosen: Option<&str>, has_vm| super::pick([env.map(Into::into), chosen.map(Into::into)], has_vm);
        assert_eq!(pick(None, None, false), "wsl", "a new install");
        assert_eq!(pick(None, None, true), "vm", "an install from when the VM was the default");
        assert_eq!(pick(None, Some("wsl\n"), true), "wsl");
        assert_eq!(pick(None, Some("vm"), false), "vm");
        assert_eq!(pick(Some("wsl"), Some("vm"), true), "wsl");
        assert_eq!(pick(Some("hyperv"), Some("vm"), false), "vm", "not an engine");
    }

    #[test]
    fn passes_logins_only_to_commands_that_need_them() {
        let config = std::cell::Cell::new(r#"{"auths":{"ghcr.io":{"auth":"dTpw"}}}"#);
        let set = |args: &[&str], own: Option<&str>| {
            let get = |k: &str| match k {
                "FORGE_REGISTRY_USER" | "FORGE_REGISTRY_PASSWORD" | "AWS_SECRET_ACCESS_KEY" => Some("secret".to_string()),
                "USERPROFILE" => Some(r"C:\Users\me".into()),
                "DOCKER_CONFIG" => own.map(Into::into),
                _ => None,
            };
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let vars = super::vars(&args, get, |f| f.ends_with(r"\config.json").then(|| config.get().to_string()));
            vars.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
        };
        let (file, login) = ("DOCKER_CONFIG=/mnt/c/Users/me/.docker", "FORGE_REGISTRY_USER=secret FORGE_REGISTRY_PASSWORD=secret");
        assert_eq!(set(&["pull", "ghcr.io/me/app"], None), file);
        assert_eq!(set(&["up"], Some(r"D:\docker")), "DOCKER_CONFIG=/mnt/d/docker");
        assert_eq!(set(&["push", "web", "ghcr.io/me/app"], None), format!("{login} {file}"));
        assert_eq!(set(&["k8s", "deploy", "--push=ghcr.io/me"], None), format!("{login} {file}"));
        assert_eq!(set(&["k8s", "render"], None), file);
        config.set(r#"{"auths":{"ghcr.io":{}},"credsStore":"desktop"}"#);
        assert_eq!(set(&["run", "alpine"], None), "", "a login made in the engine still counts");
    }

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
