//! Local images (`forge images`, `forge rmi`) and Docker Hub search, as JSON for the desktop app.

use super::{aside, data_dir, dir, lock};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Every unpacked image, with its size on disk and whether a container runs from it.
pub fn images() -> Result<Value> {
    let root = data_dir().join("images");
    let mut found = vec![];
    for e in fs::read_dir(&root).into_iter().flatten() {
        let dir = e?.path();
        let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if half_pulled(&id) || !dir.join("config.json").exists() {
            continue;
        }
        let config: Value = serde_json::from_slice(&fs::read(dir.join("config.json"))?).with_context(|| format!("image {id}"))?;
        let used = in_use(&dir); // before entering the user namespace, which can't see other containers
        found.push((id, dir, config, used));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    if !found.is_empty() {
        let _ = crate::linux::enter_userns(nix::sched::CloneFlags::empty()); // some directories are closed to us outside it; without it sizes come out low
    }
    let list = found.iter().map(|(id, dir, config, used)| {
        json!({
            "id": id,
            // Images pulled before forge recorded the reference only have the directory name.
            "name": fs::read_to_string(dir.join("ref")).unwrap_or_else(|_| id.clone()),
            "created": config["created"],
            "size": disk_usage(&dir.join("rootfs")),
            "in_use": used,
        })
    });
    Ok(list.collect())
}

/// An image being pulled, or replaced under a running container: `<name>.tmp<number>`.
pub(super) fn half_pulled(id: &str) -> bool {
    id.rsplit_once(".tmp").is_some_and(|(_, pid)| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// Delete an image by reference (or by the id `forge images` shows).
pub fn remove(reference: &str) -> Result<()> {
    let mut dir = dir(reference);
    // An id must be a directory in `images`: `..` would be forge's whole data dir.
    if !dir.join("config.json").exists() && !matches!(reference, "" | "." | "..") && !reference.contains('/') {
        dir.set_file_name(reference);
    }
    if !dir.join("config.json").exists() {
        bail!("no image {reference}");
    }
    let _lock = lock(&dir)?;
    if in_use(&dir) {
        bail!("image {reference} is in use by a running container; stop it first");
    }
    // Rename first, so an interrupted delete never leaves half an image that looks complete.
    let gone = aside(&dir)?;
    fs::rename(&dir, &gone)?;
    remove_tree(&gone)
}

/// Delete files owned by subuids, which takes root of the user namespace.
pub fn remove_tree(path: &Path) -> Result<()> {
    remove_trees(&[path.into()])
}

pub fn remove_trees(paths: &[PathBuf]) -> Result<()> {
    let ok = std::process::Command::new(crate::exe()).args(["unshare", "--", "rm", "-rf", "--"]).args(paths).status()?.success();
    if !ok {
        bail!("could not delete {}", paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", "));
    }
    Ok(())
}

/// Delete the overlays a SIGKILLed `forge run` left behind. Its container died with it (pdeathsig).
pub fn sweep_containers() {
    let dead = dead_containers(&data_dir().join("containers"));
    if !dead.is_empty() {
        if let Err(e) = remove_trees(&dead) {
            eprintln!("forge: {e}");
        }
    }
}

/// `<dir>/<name>-<pid>` entries whose pid is gone. A pid some other process reuses keeps its entry: a leak beats
/// deleting a live container's files. Anything else, such as `cri-<id>`, is never touched.
fn dead_containers(dir: &Path) -> Vec<PathBuf> {
    // Only a pid as `{}` prints it: a 32-digit CRI id with leading zeros can still parse as a u32.
    let pid = |e: &fs::DirEntry| {
        let s = e.file_name().to_str()?.rsplit_once('-')?.1.to_owned();
        s.parse::<u32>().ok().filter(|p| p.to_string() == s)
    };
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter(|e| pid(e).is_some_and(|p| !Path::new(&format!("/proc/{p}")).exists())).map(|e| e.path()).collect()
}

/// Is this image the lowest layer of a live container's (or build step's) overlay?
pub fn in_use(dir: &Path) -> bool {
    // mountinfo writes spaces as \040.
    let lower = format!("{},", dir.join("rootfs").display().to_string().replace(' ', "\\040"));
    let procs = fs::read_dir("/proc").into_iter().flatten().flatten();
    procs.filter_map(|p| fs::read_to_string(p.path().join("mountinfo")).ok()).any(|m| m.contains(&lower))
}

/// Bytes allocated under `path`, not following symlinks.
pub fn disk_usage(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    let mut seen = std::collections::HashSet::new(); // hard links count once
    let mut todo: Vec<PathBuf> = vec![path.into()];
    while let Some(p) = todo.pop() {
        let Ok(m) = p.symlink_metadata() else { continue };
        if m.nlink() == 1 || m.is_dir() || seen.insert((m.dev(), m.ino())) {
            total += m.blocks() * 512;
        }
        if m.is_dir() {
            todo.extend(fs::read_dir(&p).into_iter().flatten().flatten().map(|e| e.path()));
        }
    }
    total
}

/// Docker Hub repositories matching `term`.
pub fn search(term: &str) -> Result<Value> {
    let found: Value = {
        let mut resp = ureq::get("https://hub.docker.com/v2/search/repositories/")
            .query("query", term)
            .query("page_size", "50")
            .call()
            .context("search Docker Hub")?;
        serde_json::from_reader(resp.body_mut().as_reader()).context("Docker Hub's answer")?
    };
    let rows = found["results"].as_array().context("Docker Hub's answer has no results")?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({
                "name": r["repo_name"], "description": r["short_description"],
                "stars": r["star_count"], "pulls": r["pull_count"], "official": r["is_official"],
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_half_pulled_images_apart() {
        assert!(half_pulled("alpine.tmp522960"));
        assert!(!half_pulled("alpine") && !half_pulled("me_app_v1.tmp") && !half_pulled("app.tmpfs"));
    }

    #[test]
    fn finds_only_dead_containers() {
        let dir = std::env::temp_dir().join(format!("forge-sweep-test-{}", std::process::id()));
        let me = std::process::id();
        for n in [format!("api-1-{me}"), format!("forge-{}", u32::MAX), format!("cri-0000000000000000000000{}", u32::MAX), "loose".into()] {
            fs::create_dir_all(dir.join(n)).unwrap();
        }
        assert_eq!(dead_containers(&dir), vec![dir.join(format!("forge-{}", u32::MAX))]);
        assert!(dead_containers(&dir.join("missing")).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_to_remove_what_is_not_an_image() {
        for r in ["", ".", "..", "no-such-image-here"] {
            assert!(remove(r).is_err(), "{r:?}");
        }
    }
}
