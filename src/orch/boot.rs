//! `forge enable`: start a project when the machine starts, with a systemd user service.

use super::project;
use crate::config::Config;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn unit(file: &Path) -> Result<(String, PathBuf)> {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let config = config.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config"))).context("HOME is not set")?;
    let name = format!("forge-{}.service", project(file)?.1);
    Ok((name.clone(), config.join("systemd/user").join(name)))
}

fn systemctl(args: &[&str]) -> Result<()> {
    let st = Command::new("systemctl").arg("--user").args(args).status().context("run systemctl: this needs systemd")?;
    if !st.success() {
        bail!("systemctl --user {} failed ({st})", args.join(" "));
    }
    Ok(())
}

pub fn enable(file: &Path) -> Result<()> {
    let file = file.canonicalize().with_context(|| format!("read {}", file.display()))?;
    Config::load(&file)?;
    let (name, path) = unit(&file)?;
    fs::create_dir_all(path.parent().unwrap())?;
    let env = ["PATH", "XDG_DATA_HOME"].iter().filter_map(|k| Some((*k, std::env::var(k).ok()?)));
    fs::write(&path, text(&std::env::current_exe()?, &file, &env.collect::<Vec<_>>())?)?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--quiet", &name])?;
    println!("{name}: starts with the machine from now on; start it now with `forge up -d` or `systemctl --user start {name}`");
    // Without lingering systemd runs a user's services only while they are logged in.
    let linger = Command::new("loginctl").args(["enable-linger", &nix::unistd::getuid().to_string()]).stdin(Stdio::null()).status();
    if !linger.is_ok_and(|s| s.success()) {
        bail!("it starts only when you log in, until you run: sudo loginctl enable-linger \"$USER\"");
    }
    Ok(())
}

pub fn disable(file: &Path) -> Result<()> {
    let (name, path) = unit(file)?;
    if !path.exists() {
        bail!("{name} is not enabled");
    }
    systemctl(&["disable", "--quiet", &name])?;
    fs::remove_file(&path)?;
    systemctl(&["daemon-reload"])?;
    println!("{name}: no longer starts with the machine; it keeps running if it does now");
    Ok(())
}

fn text(exe: &Path, file: &Path, env: &[(&str, String)]) -> Result<String> {
    // systemd expands % everywhere, and $ in commands.
    let quote = |s: &str| -> Result<String> {
        if s.contains(|c: char| c.is_control()) {
            bail!("{s:?}: systemd takes no control characters");
        }
        Ok(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%")))
    };
    let path = |p: &Path| quote(&p.to_str().with_context(|| format!("{} is not UTF-8", p.display()))?.replace('$', "$$"));
    let env = env.iter().map(|(k, v)| Ok(format!("Environment={}\n", quote(&format!("{k}={v}"))?))).collect::<Result<String>>()?;
    Ok(format!(
        "[Unit]\nDescription=forge project {}\n\n[Service]\n{env}\
         # pasta needs the machine's network to be up; go on without it after a while.\n\
         ExecStartPre=-/bin/sh -c 'for i in $$(seq 30); do ip route get 1.1.1.1 >/dev/null 2>&1 && break; sleep 1; done'\n\
         ExecStart={} up --keep --file {}\n\
         Restart=on-failure\nRestartSec=5\nKillMode=mixed\nTimeoutStopSec=90\nDelegate=yes\n\n[Install]\nWantedBy=default.target\n",
        project(file)?.1,
        path(exe)?,
        path(file)?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths() {
        let t = text(Path::new("/opt/a b/forge"), Path::new("/srv/50% \"$x\"/forge.toml"), &[("PATH", "/bin:/a%b$c".into())]).unwrap();
        assert!(t.contains("ExecStart=\"/opt/a b/forge\" up --keep --file \"/srv/50%% \\\"$$x\\\"/forge.toml\"\n"), "{t}");
        assert!(t.contains("Environment=\"PATH=/bin:/a%%b$c\"\n"), "{t}");
        assert!(text(Path::new("/f"), Path::new("/a\nExecStart=x/forge.toml"), &[]).is_err());
    }
}
