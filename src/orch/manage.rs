//! Changing a running project (apply, scale, restart) and single-image projects made by `forge create`.

use super::check::Runs;
use super::{alive, named_volume, own_project, read_state, state_dir, wait_gone};
use crate::config::Config;
use crate::image::data_dir;
use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Replica counts set by `forge scale`, and when (Unix nanoseconds, so the same count again is news); the controller reads them on every pass, and `forge up` starts without them.
pub fn scale_file(project: &str) -> PathBuf {
    state_dir(project).join("scale.json")
}

pub fn read_scale(project: &str) -> BTreeMap<String, (u32, u64)> {
    fs::read(scale_file(project)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Run `n` replicas of a service until the project stops, whatever its file says; 0 stops the service. One with
/// `autoscale` goes on from `n`, within its limits.
pub fn scale(file: &Path, service: &str, n: u32) -> Result<()> {
    let (_, project) = own_project(file)?;
    let st = read_state(&project).filter(|s| alive(s.controller, "up")).with_context(|| format!("project {project} is not running"))?;
    if !st.desired.contains_key(service) {
        bail!("project {project} has no service {service}");
    }
    let mut all = read_scale(&project);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    all.insert(service.into(), (n, now));
    write_whole(&scale_file(&project), &serde_json::to_vec(&all)?)
}

/// Write by renaming into place, so a reader never sees half of it.
pub fn write_whole(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    Ok(fs::rename(tmp, path)?)
}

/// Left by `forge apply`: the controller loads the services file again when it finds it.
pub fn apply_marker(project: &str) -> PathBuf {
    state_dir(project).join("apply")
}

/// The services file as the controller last loaded it. A controller that takes over running replicas loads this one,
/// so an edit not yet applied stays out.
pub fn applied_file(project: &str) -> PathBuf {
    state_dir(project).join("applied.toml")
}

/// Have a running `forge up` or `forge cluster up` load the services file again and roll out what changed. They read it
/// only then and when they start.
pub fn apply(file: &Path) -> Result<()> {
    Config::load(file)?.start_order()?; // what the controller would refuse, said here
    let (_, project) = own_project(file)?;
    let mut asked = false;
    // A dead controller's keeper is about to start another, which looks for the marker.
    if read_state(&project).is_some_and(|s| alive(s.controller, "up") || s.keeper.is_some_and(|k| alive(k, "up"))) {
        fs::write(apply_marker(&project), "")?;
        asked = true;
    }
    if super::cluster::running(&project) {
        fs::write(super::cluster::apply_marker(&project), "")?;
        asked = true;
    }
    if !asked {
        bail!("project {project} is not running; `forge up` reads {} as it starts", file.display());
    }
    println!("forge: project {project} reads {} within a second and rolls out what changed", file.display());
    Ok(())
}

/// Exists while a replica is being restarted on request, so the controller doesn't take its exit for a crash.
pub fn restart_marker(project: &str, name: &str) -> PathBuf {
    state_dir(project).join(format!("restart-{name}"))
}

/// Stop one replica; its controller starts a new one.
pub fn restart(file: &Path, name: &str) -> Result<()> {
    let pid = super::inspect::replica_pid(file, name)?;
    let (_, project) = own_project(file)?;
    if !read_state(&project).is_some_and(|s| alive(s.controller, "up")) {
        bail!("project {project} has no controller to start {name} again");
    }
    fs::write(restart_marker(&project, name), "")?;
    for (sig, wait) in [(Signal::SIGTERM, 10), (Signal::SIGKILL, 5)] {
        let _ = kill(Pid::from_raw(pid as i32), sig);
        if wait_gone(&[(pid, name)], Duration::from_secs(wait)) {
            return Ok(());
        }
    }
    bail!("{name} (pid {pid}) does not stop")
}

fn app_file(name: &str) -> PathBuf {
    data_dir().join("apps").join(name).join("forge.toml")
}

/// Services files made by `forge create`, as (name, file).
pub fn apps() -> Vec<(String, PathBuf)> {
    super::inspect::names(&data_dir().join("apps")).into_iter().map(|n| (n.clone(), app_file(&n))).filter(|(_, f)| f.exists()).collect()
}

pub struct App {
    pub image: String,
    pub ports: Vec<String>,
    pub volumes: Vec<String>,
    pub env: Vec<String>,
    pub cmd: Vec<String>,
}

/// The name becomes a directory, a project, a service and a hostname.
pub fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('-') || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("name {name:?}: use letters, digits and -");
    }
    Ok(())
}

/// `forge run -d`: `forge create` and `forge up -d` in one.
pub fn run_detached(name: &str, mut app: App) -> Result<()> {
    // The services file lies elsewhere, so paths relative to here must become absolute.
    if Path::new(&app.image).is_dir() {
        app.image = fs::canonicalize(&app.image)?.display().to_string();
    }
    for v in &mut app.volumes {
        if named_volume(v)?.is_none() {
            let p = crate::parse_volume(v)?;
            *v = format!("{}:{}{}", p.host.display(), p.ctr, if p.ro { ":ro" } else { "" });
        }
    }
    let file = create(name, &app)?;
    if let Err(e) = super::up_detached(&file) {
        let _ = remove(name); // so the same command can be tried again
        return Err(e);
    }
    println!("forge: its log: forge logs -f '{}'; stop and delete it: forge rm {name}", file.display());
    Ok(())
}

/// Write a services file that runs one image, so it can be started, stopped and inspected like any project.
pub fn create(name: &str, app: &App) -> Result<PathBuf> {
    check_name(name)?;
    let file = app_file(name);
    if file.exists() || read_state(name).is_some() {
        bail!("a project named {name} already exists");
    }
    own_project(&file)?;
    let text = services_file(name, app)?;
    let runs = Runs::new(Path::new("/"), &app.image, &app.cmd, app.env.clone())?;
    runs.check(Path::new("/"), &app.volumes).map_err(|e| anyhow::anyhow!("{e:#}"))?; // on one line, for the app's form
    if let Some(program) = runs.needs_terminal() {
        bail!("command {program:?} alone waits for someone to type, but a service has no terminal, so it would end at once; give a command that keeps running, such as `{program} FILE`");
    }
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(&file, text)?;
    Ok(file)
}

fn services_file(name: &str, app: &App) -> Result<String> {
    for v in &app.volumes {
        if named_volume(v)?.is_none() && !v.starts_with('/') {
            bail!("volume {v:?}: want NAME:/path or /host/path:/path");
        }
    }
    for p in &app.ports {
        crate::parse_port(p)?;
    }
    let env: BTreeMap<&str, &str> = app.env.iter().map(|e| e.split_once('=').with_context(|| format!("env {e:?}: want KEY=VALUE"))).collect::<Result<_>>()?;
    let service: Value = json!({"image": app.image, "ports": app.ports, "volumes": app.volumes, "cmd": app.cmd, "env": env});
    let text = toml::to_string(&json!({"services": {name: service}}))?;
    Config::parse(&text)?;
    Ok(text)
}

/// Stop and delete a project made by `forge create`; its named volumes stay.
pub fn remove(name: &str) -> Result<()> {
    let (_, file) = apps().into_iter().find(|(n, _)| n == name).with_context(|| format!("no project {name} made by `forge create`"))?;
    super::down(&file, false)?;
    Ok(fs::remove_dir_all(file.parent().unwrap())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_services_file_that_parses() {
        let mut app = App {
            image: "redis:alpine".into(),
            ports: vec!["127.0.0.1:6379:6379".into()],
            volumes: vec!["data:/data".into(), "/srv:/srv:ro".into()],
            env: vec!["A=b=\"c\"\n[services.x]".into()],
            cmd: vec!["redis-server".into(), "--save \"\"".into()],
        };
        let cfg = Config::parse(&services_file("cache", &app).unwrap()).unwrap();
        let s = &cfg.services["cache"];
        assert_eq!((cfg.services.len(), s.image.as_deref(), &s.cmd, &s.volumes), (1, Some("redis:alpine"), &app.cmd, &app.volumes));
        assert_eq!(s.env["A"], "b=\"c\"\n[services.x]");
        app.volumes = vec!["./data:/data".into()];
        assert!(services_file("cache", &app).is_err());
        for bad in ["", "..", "a/b", "-x", "a b"] {
            assert!(create(bad, &app).is_err(), "{bad:?}");
        }
    }
}
