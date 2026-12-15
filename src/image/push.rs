//! Package a rootfs directory as a one-layer OCI image and push it with the registry HTTP API v2.

use super::{HashWriter, Registry, expect, oci_arch, parse_ref};
use anyhow::{Context, Result, bail};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io;
use std::path::Path;

/// The runtime settings stored in the image config; empty fields are left to the runtime's defaults.
#[derive(Default)]
pub struct ImageConfig {
    /// `KEY=VALUE` entries.
    pub env: Vec<String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub workdir: String,
    pub user: String,
}

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

/// Push `rootfs` as a one-layer image to `reference` (e.g. `localhost:5000/demo/api:v1`, `ghcr.io/org/app:tag`)
/// and return the pushed image as `name@sha256:...`. The same directory always gives the same digest.
/// Credentials: ~/.docker/config.json or FORGE_REGISTRY_USER/PASSWORD; localhost registries use plain http.
pub fn push_rootfs(rootfs: &Path, cfg: &ImageConfig, reference: &str) -> Result<String> {
    if reference.contains('@') {
        bail!("{reference}: push to a tag, not a digest");
    }
    let (layer, diff_id) = layer(rootfs).with_context(|| format!("package {}", rootfs.display()))?;
    let config = config_json(cfg, &diff_id);
    let manifest = manifest_json(&config, &layer);

    let (registry, repo, tag) = parse_ref(reference);
    let mut reg = Registry::new(&registry, repo, "pull,push");
    eprintln!("pushing {registry}/{}:{tag}", reg.repo);
    upload(&mut reg, &layer)?;
    upload(&mut reg, &config)?;
    let url = reg.url(&format!("manifests/{tag}"));
    expect(reg.send("PUT", &url, &[("Content-Type", MANIFEST)], &manifest)?, 201, &format!("PUT {url}"))?;

    let name = match reference.rsplit_once(':') {
        Some((n, t)) if !t.contains('/') => n,
        _ => reference,
    };
    Ok(format!("{name}@{}", sha256(&manifest)))
}

/// `forge push`: `args` is `SOURCE REF`, or just `REF` with `service` (a service of the `file` forge.toml).
pub fn run(file: &Path, service: Option<&str>, args: &[String]) -> Result<()> {
    let (rootfs, cfg, reference) = match (service, args) {
        (None, [source, reference]) => (source.into(), ImageConfig::default(), reference),
        (Some(name), [reference]) => {
            let (rootfs, cfg) = service_image(file, name)?;
            (rootfs, cfg, reference)
        }
        _ => bail!("usage: forge push SOURCE_DIR REF, or forge push [-f FILE] --service NAME REF"),
    };
    println!("{}", push_rootfs(&rootfs, &cfg, reference)?);
    Ok(())
}

/// The rootfs (built first for `build =` services) and image config of a forge.toml service.
pub fn service_image(file: &Path, name: &str) -> Result<(std::path::PathBuf, ImageConfig)> {
    let config = crate::config::Config::load(file)?;
    let svc = config.services.get(name).with_context(|| format!("no service {name} in {}", file.display()))?;
    let base = file.parent().unwrap_or(Path::new(""));
    let rootfs = match (&svc.build, &svc.image) {
        (Some(dir), _) => {
            let target = crate::build::service(&base.join(dir)).with_context(|| format!("build {name}"))?.0;
            if !Path::new(&target).is_dir() {
                // A Dockerfile's image brings its own settings; the service's go on top, as `forge run` does it.
                let img = super::get(&target, false)?;
                let env = img.env.into_iter().filter(|e| !e.split_once('=').is_some_and(|(k, _)| svc.env.contains_key(k)));
                let env = env.chain(svc.env.iter().map(|(k, v)| format!("{k}={v}"))).collect();
                let cmd = if svc.cmd.is_empty() { img.cmd } else { svc.cmd.clone() };
                return Ok((img.rootfs, ImageConfig { env, entrypoint: img.entrypoint, cmd, workdir: img.workdir, user: img.user }));
            }
            target.into()
        }
        (None, Some(img)) if base.join(img).is_dir() => base.join(img),
        (None, img) => bail!("service {name} uses image {}: it's already in a registry", img.as_deref().unwrap_or("")),
    };
    let mut env: Vec<String> = svc.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    // An image's Env replaces the runtime's default, and PATH is what finds a relative Cmd.
    if !svc.env.contains_key("PATH") {
        env.insert(0, "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    }
    Ok((rootfs, ImageConfig { env, cmd: svc.cmd.clone(), ..Default::default() }))
}

/// Upload `blob` unless the registry already has it: POST for an upload URL, then one monolithic PUT.
fn upload(reg: &mut Registry, blob: &[u8]) -> Result<()> {
    let digest = sha256(blob);
    let url = reg.url(&format!("blobs/{digest}"));
    if reg.send("HEAD", &url, &[], &[])?.status() == 200 {
        eprintln!("  exists   {digest}");
        return Ok(());
    }
    eprintln!("  upload   {digest} ({} bytes)", blob.len());
    let post = reg.url("blobs/uploads/");
    let resp = expect(reg.send("POST", &post, &[], &[])?, 202, &format!("POST {post}"))?;
    let location = resp.headers().get("location").and_then(|l| l.to_str().ok()).context("upload reply without Location")?;
    let put = upload_url(&reg.base, &post, location, &digest);
    expect(reg.send("PUT", &put, &[("Content-Type", "application/octet-stream")], blob)?, 201, "PUT blob")?;
    Ok(())
}

/// The URL that completes an upload: `location` resolved against the POST URL, plus the `digest` query.
fn upload_url(base: &str, post: &str, location: &str, digest: &str) -> String {
    let url = if location.contains("://") {
        location.to_string()
    } else if location.starts_with('/') {
        format!("{base}{location}")
    } else {
        format!("{post}{location}") // `post` ends in `/`: a relative path lands next to it
    };
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}digest={digest}")
}

fn sha256(bytes: &[u8]) -> String {
    let hex: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// The gzipped layer and its diff_id (digest of the uncompressed tar). Reproducible: entries sorted by
/// name, mtimes 0, files owned by us become root, subuid-owned files keep their container-side ids.
// shortcut: the compressed layer is held in memory, stream it through a temp file if rootfs dirs grow past a few hundred MB.
// shortcut: subuid-owned files we can't read (e.g. 0600) fail the push, package inside the user namespace if pushing pulled images matters.
fn layer(rootfs: &Path) -> Result<(Vec<u8>, String)> {
    let (uid, gid) = (nix::unistd::getuid().as_raw(), nix::unistd::getgid().as_raw());
    let ranges = crate::linux::subid_ranges();
    let ids = |meta: &fs::Metadata| {
        use std::os::unix::fs::MetadataExt;
        (container_id(meta.uid(), uid, ranges.map(|r| r.0)), container_id(meta.gid(), gid, ranges.map(|r| r.1)))
    };
    let mut diff = Sha256::new();
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()); // gzip header mtime is 0
    let mut tar = tar::Builder::new(HashWriter(gz, &mut diff));
    add_dir(&mut tar, rootfs, Path::new(""), &ids)?;
    let gz = tar.into_inner()?.0.finish()?;
    let diff_id = format!("sha256:{}", diff.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>());
    Ok((gz, diff_id))
}

/// A host uid/gid as the container sees it: ours is 0, our subordinate range starts at 1, the rest is nobody.
fn container_id(host: u32, ours: u32, range: Option<(u32, u32)>) -> u64 {
    match range {
        _ if host == ours => 0,
        Some((start, count)) if host >= start && host - start < count => u64::from(host - start) + 1,
        _ => 65534,
    }
}

fn add_dir<W: io::Write>(tar: &mut tar::Builder<W>, root: &Path, rel: &Path, ids: &dyn Fn(&fs::Metadata) -> (u64, u64)) -> Result<()> {
    let mut names = fs::read_dir(root.join(rel))?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>()?;
    names.sort();
    for name in names {
        let rel = rel.join(name);
        let path = root.join(&rel);
        let meta = path.symlink_metadata()?;
        let mut h = tar::Header::new_gnu();
        h.set_metadata_in_mode(&meta, tar::HeaderMode::Complete);
        h.set_mtime(0);
        let (u, g) = ids(&meta);
        h.set_uid(u);
        h.set_gid(g);
        let kind = meta.file_type();
        // shortcut: hard links are stored as copies and xattrs (file capabilities) are dropped, keep them if an image needs them.
        if kind.is_dir() {
            tar.append_data(&mut h, &rel, io::empty())?;
            add_dir(tar, root, &rel, ids)?;
        } else if kind.is_file() {
            tar.append_data(&mut h, &rel, File::open(&path).with_context(|| format!("read {}", path.display()))?)?;
        } else if kind.is_symlink() {
            tar.append_link(&mut h, &rel, fs::read_link(&path)?)?;
        } // fifos, sockets and device nodes are skipped: containers get /dev from the runtime
    }
    Ok(())
}

fn config_json(cfg: &ImageConfig, diff_id: &str) -> Vec<u8> {
    // No `created` field: a timestamp would make every push a new digest.
    let config = json!({
        "architecture": oci_arch(),
        "os": "linux",
        "config": {"Env": cfg.env, "Entrypoint": cfg.entrypoint, "Cmd": cfg.cmd, "WorkingDir": cfg.workdir, "User": cfg.user},
        "rootfs": {"type": "layers", "diff_ids": [diff_id]},
    });
    serde_json::to_vec(&config).expect("JSON values serialize")
}

fn manifest_json(config: &[u8], layer: &[u8]) -> Vec<u8> {
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": MANIFEST,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": sha256(config), "size": config.len()},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": sha256(layer), "size": layer.len()}],
    });
    serde_json::to_vec(&manifest).expect("JSON values serialize")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn joins_upload_urls() {
        let post = "http://localhost:5000/v2/demo/api/blobs/uploads/";
        let base = "http://localhost:5000";
        assert_eq!(upload_url(base, post, "/v2/demo/api/blobs/uploads/u1?_state=x", "sha256:ab"), "http://localhost:5000/v2/demo/api/blobs/uploads/u1?_state=x&digest=sha256:ab");
        assert_eq!(upload_url(base, post, "/v2/demo/api/blobs/uploads/u1", "sha256:ab"), "http://localhost:5000/v2/demo/api/blobs/uploads/u1?digest=sha256:ab");
        assert_eq!(upload_url(base, post, "https://s3.example/up?sig=1", "sha256:ab"), "https://s3.example/up?sig=1&digest=sha256:ab");
        assert_eq!(upload_url(base, post, "u1", "sha256:ab"), format!("{post}u1?digest=sha256:ab"));
    }

    #[test]
    fn maps_owners() {
        assert_eq!(container_id(1000, 1000, Some((100000, 65536))), 0);
        assert_eq!(container_id(100000, 1000, Some((100000, 65536))), 1);
        assert_eq!(container_id(165535, 1000, Some((100000, 65536))), 65536);
        assert_eq!(container_id(165536, 1000, Some((100000, 65536))), 65534);
        assert_eq!(container_id(0, 1000, None), 65534);
    }

    #[test]
    fn layers_are_reproducible() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("target/tmp/push-test-{}", std::process::id()));
        fs::create_dir_all(dir.join("etc")).unwrap();
        fs::write(dir.join("etc/b"), "b").unwrap();
        fs::write(dir.join("a"), "a").unwrap();
        std::os::unix::fs::symlink("etc/b", dir.join("link")).unwrap();
        let (gz1, diff1) = layer(&dir).unwrap();
        File::options().write(true).open(dir.join("a")).unwrap().set_modified(std::time::SystemTime::now()).unwrap();
        let (gz2, diff2) = layer(&dir).unwrap();
        assert_eq!((sha256(&gz1), &diff1), (sha256(&gz2), &diff2));

        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&gz1[..]));
        let entries: Vec<_> = tar
            .entries()
            .unwrap()
            .map(|e| {
                let h = e.unwrap().header().clone();
                (h.path().unwrap().display().to_string(), h.mtime().unwrap(), h.uid().unwrap())
            })
            .collect();
        let names: Vec<_> = entries.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(names, ["a", "etc", "etc/b", "link"]);
        assert!(entries.iter().all(|e| e.1 == 0 && e.2 == 0));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn config_and_manifest_shape() {
        let cfg = ImageConfig { env: vec!["A=1".into()], cmd: vec!["/api".into()], ..Default::default() };
        let config = config_json(&cfg, "sha256:00");
        let c: Value = serde_json::from_slice(&config).unwrap();
        assert_eq!((c["os"].as_str(), c["architecture"].as_str()), (Some("linux"), Some(oci_arch())));
        assert_eq!(c["config"]["Cmd"], json!(["/api"]));
        assert_eq!(c["config"]["Env"], json!(["A=1"]));
        assert_eq!(c["rootfs"], json!({"type": "layers", "diff_ids": ["sha256:00"]}));

        let m: Value = serde_json::from_slice(&manifest_json(&config, b"layer")).unwrap();
        assert_eq!(m["schemaVersion"], 2);
        assert_eq!(m["mediaType"], MANIFEST);
        assert_eq!(m["config"]["digest"].as_str(), Some(sha256(&config).as_str()));
        assert_eq!(m["config"]["size"], config.len());
        assert_eq!(m["layers"][0]["digest"].as_str(), Some(sha256(b"layer").as_str()));
        assert_eq!(m["layers"][0]["mediaType"], "application/vnd.oci.image.layer.v1.tar+gzip");
    }
}
