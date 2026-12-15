//! OCI / Docker registry pull: manifest (+ index for multi-arch), config, layers unpacked into a flat
//! rootfs under the user's data dir. Every blob is sha256-checked before it is used.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};

pub struct Image {
    pub rootfs: PathBuf,
    pub env: Vec<String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub workdir: String,
    /// Image `User`: a name or uid, optionally `:group`; empty = root.
    pub user: String,
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("fastcon")
}

/// Where an image reference is unpacked: `config.json` and `rootfs/`.
pub fn dir(reference: &str) -> PathBuf {
    data_dir().join("images").join(reference.replace(['/', ':', '@'], "_"))
}

/// Use the local copy if present, else pull.
pub fn get(reference: &str, force_pull: bool) -> Result<Image> {
    let dir = dir(reference);
    if force_pull || !dir.join("config.json").exists() {
        pull_in_userns(reference, &dir)?;
    }
    let config: Value = serde_json::from_slice(&fs::read(dir.join("config.json"))?)?;
    let c = &config["config"];
    let strings = |v: &Value| -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect()
    };
    Ok(Image {
        rootfs: dir.join("rootfs"),
        env: strings(&c["Env"]),
        entrypoint: strings(&c["Entrypoint"]),
        cmd: strings(&c["Cmd"]),
        workdir: c["WorkingDir"].as_str().filter(|s| !s.is_empty()).unwrap_or("/").to_string(),
        user: c["User"].as_str().unwrap_or("").to_string(),
    })
}

/// `alpine` -> (registry-1.docker.io, library/alpine, latest); `ghcr.io/a/b@sha256:..` -> (ghcr.io, a/b, sha256:..).
fn parse_ref(r: &str) -> (String, String, String) {
    let (name, tag) = match r.split_once('@') {
        Some((n, d)) => (n, d.to_string()),
        None => match r.rsplit_once(':') {
            Some((n, t)) if !t.contains('/') => (n, t.to_string()),
            _ => (r, "latest".to_string()),
        },
    };
    let (registry, repo) = match name.split_once('/') {
        Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" => (first.to_string(), rest.to_string()),
        _ => ("docker.io".to_string(), name.to_string()),
    };
    let repo = if registry == "docker.io" && !repo.contains('/') { format!("library/{repo}") } else { repo };
    let registry = if registry == "docker.io" { "registry-1.docker.io".to_string() } else { registry };
    (registry, repo, tag)
}

struct Registry {
    agent: ureq::Agent,
    base: String,
    repo: String,
    token: Option<String>,
}

impl Registry {
    fn get(&mut self, path: &str, accept: &str) -> Result<ureq::http::Response<ureq::Body>> {
        let url = format!("{}/v2/{}/{path}", self.base, self.repo);
        for _ in 0..2 {
            let mut req = self.agent.get(&url).header("Accept", accept);
            if let Some(t) = &self.token {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            let resp = req.call().with_context(|| format!("GET {url}"))?;
            match resp.status().as_u16() {
                200 => return Ok(resp),
                401 if self.token.is_none() => self.login(&resp)?,
                s => bail!("GET {url}: HTTP {s}"),
            }
        }
        bail!("GET {url}: unauthorized (private image? only anonymous pulls are supported)")
    }

    /// Anonymous bearer token from the realm named in WWW-Authenticate.
    fn login(&mut self, resp: &ureq::http::Response<ureq::Body>) -> Result<()> {
        let header = resp.headers().get("www-authenticate").and_then(|h| h.to_str().ok()).unwrap_or("");
        let Some(params) = header.strip_prefix("Bearer ") else { bail!("unsupported auth: {header:?}") };
        let field = |k: &str| {
            params.split(',').find_map(|kv| kv.trim().strip_prefix(k)?.strip_prefix("=\"")?.strip_suffix('"'))
        };
        let realm = field("realm").context("auth realm missing")?;
        let mut req = self.agent.get(realm).query("scope", format!("repository:{}:pull", self.repo));
        if let Some(service) = field("service") {
            req = req.query("service", service);
        }
        let body: Value = serde_json::from_str(&req.call()?.body_mut().read_to_string()?)?;
        let token = body["token"].as_str().or(body["access_token"].as_str()).context("no token in auth reply")?;
        self.token = Some(token.to_string());
        Ok(())
    }

    fn json(&mut self, path: &str, accept: &str, digest: Option<&str>) -> Result<Value> {
        let bytes = self.get(path, accept)?.body_mut().with_config().limit(16 << 20).read_to_vec()?;
        if let Some(d) = digest {
            verify(d, &Sha256::digest(&bytes))?;
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}

fn verify(digest: &str, actual: &[u8]) -> Result<()> {
    let Some(want) = digest.strip_prefix("sha256:") else { bail!("unsupported digest {digest}") };
    let got: String = actual.iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        bail!("digest mismatch for {digest}: got sha256:{got}");
    }
    Ok(())
}

const MANIFEST_TYPES: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// Pull as root of our user namespace, so layer files keep their owners (mapped into the subuid
/// range) and later re-pulls can delete them again.
fn pull_in_userns(reference: &str, dest: &Path) -> Result<()> {
    use nix::sys::wait::{WaitStatus, waitpid};
    use nix::unistd::{ForkResult, fork};
    match unsafe { fork() }.context("fork")? {
        ForkResult::Child => {
            // Stop pulling if fastcon is killed; the next pull starts over from a clean tmp dir.
            let _ = nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL);
            let r = crate::linux::enter_userns(nix::sched::CloneFlags::empty()).and_then(|owners| pull(reference, dest, owners));
            if let Err(e) = &r {
                eprintln!("fastcon: {e:#}");
            }
            std::process::exit(r.is_err() as i32);
        }
        ForkResult::Parent { child } => match waitpid(child, None) {
            Ok(WaitStatus::Exited(_, 0)) => Ok(()),
            _ => bail!("pull {reference} failed"),
        },
    }
}

/// `owners`: keep each file's uid/gid; needs the full subuid mapping (`enter_userns` returned true).
fn pull(reference: &str, dest: &Path, owners: bool) -> Result<()> {
    let (registry, repo, tag) = parse_ref(reference);
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let mut reg = Registry { agent, base: format!("https://{registry}"), repo, token: None };
    eprintln!("pulling {registry}/{}:{tag}", reg.repo);

    let pinned = tag.starts_with("sha256:").then_some(tag.as_str());
    let mut manifest = reg.json(&format!("manifests/{tag}"), MANIFEST_TYPES, pinned)?;
    if let Some(list) = manifest["manifests"].as_array() {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            a => a,
        };
        let entry = list
            .iter()
            .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == arch)
            .with_context(|| format!("no linux/{arch} image in {reference}"))?;
        let digest = entry["digest"].as_str().context("index entry without digest")?;
        manifest = reg.json(&format!("manifests/{digest}"), MANIFEST_TYPES, Some(digest))?;
    }

    // Build in a temp dir and rename, so a failed pull never leaves a half-unpacked image behind.
    let tmp = dest.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let rootfs = tmp.join("rootfs");
    fs::create_dir_all(&rootfs)?;
    let result = (|| -> Result<()> {
        let config_digest = manifest["config"]["digest"].as_str().context("manifest without config")?;
        let config = reg.json(&format!("blobs/{config_digest}"), "*/*", Some(config_digest))?;
        fs::write(tmp.join("config.json"), serde_json::to_vec(&config)?)?;

        let layers = manifest["layers"].as_array().context("manifest without layers")?;
        for (i, layer) in layers.iter().enumerate() {
            let digest = layer["digest"].as_str().context("layer without digest")?;
            let media = layer["mediaType"].as_str().unwrap_or("");
            eprintln!("  layer {}/{} {digest}", i + 1, layers.len());
            let mut blob = tempfile_in(&tmp)?;
            let mut hasher = Sha256::new();
            let mut body = reg.get(&format!("blobs/{digest}"), "*/*")?;
            io::copy(&mut body.body_mut().as_reader(), &mut HashWriter(&mut blob, &mut hasher))?;
            verify(digest, &hasher.finalize())?;
            let gzip = if media.ends_with("gzip") {
                true
            } else if media.ends_with(".tar") || media.ends_with("tar") {
                false
            } else {
                bail!("unsupported layer type {media}");
            };
            apply_layer(&rootfs, &mut blob, gzip, owners).with_context(|| format!("unpack {digest}"))?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    let _ = fs::remove_dir_all(dest);
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn tempfile_in(dir: &Path) -> Result<File> {
    let path = dir.join("blob.tmp");
    let f = File::options().read(true).write(true).create(true).truncate(true).open(&path)?;
    fs::remove_file(&path)?; // unlinked: disappears on drop
    Ok(f)
}

struct HashWriter<'a>(&'a mut File, &'a mut Sha256);
impl Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.0.write(buf)?;
        self.1.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn archive(blob: &mut File, gzip: bool) -> Result<tar::Archive<Box<dyn Read + '_>>> {
    blob.rewind()?;
    let r: Box<dyn Read> = if gzip { Box::new(flate2::read::GzDecoder::new(blob)) } else { Box::new(blob) };
    Ok(tar::Archive::new(r))
}

/// Apply one layer: whiteouts first (they only hide lower layers), then the layer's own entries.
fn apply_layer(rootfs: &Path, blob: &mut File, gzip: bool, owners: bool) -> Result<()> {
    let root = rootfs.canonicalize()?;
    for entry in archive(blob, gzip)?.entries()? {
        let entry = entry?;
        let path = entry.path()?.into_owned();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(hidden) = name.strip_prefix(".wh.") else { continue };
        let Some(parent) = safe_dir(&root, path.parent().unwrap_or(Path::new("")))? else { continue };
        if hidden == ".wh..opq" {
            for child in fs::read_dir(&parent)? {
                remove(&child?.path())?;
            }
        } else {
            remove(&parent.join(hidden))?;
        }
    }

    let mut layer = archive(blob, gzip)?;
    layer.set_preserve_ownerships(owners);
    for entry in layer.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        let whiteout = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(".wh."));
        // Rootless can't mknod; containers get /dev from the runtime anyway.
        if whiteout || kind.is_character_special() || kind.is_block_special() {
            continue;
        }
        // Replacing a dir with a file (or the reverse) across layers: clear the old one first.
        if !kind.is_dir()
            && let Some(dir) = safe_dir(&root, path.parent().unwrap_or(Path::new("")))? {
                let target = dir.join(path.file_name().unwrap_or_default());
                if target.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    remove(&target)?;
                }
            }
        entry.set_preserve_mtime(true);
        entry.set_preserve_permissions(true); // setuid bits (su, ping) only mean anything inside the userns
        entry.unpack_in(&root)?; // refuses `..` and paths escaping through symlinks
        if kind.is_dir() {
            // Keep dirs writable for us, or later layers can't write into e.g. a 0555 dir.
            use std::os::unix::fs::PermissionsExt;
            let p = root.join(&path);
            if let Ok(m) = p.symlink_metadata().map(|m| m.permissions().mode()) {
                fs::set_permissions(&p, fs::Permissions::from_mode(m | 0o700))?;
            }
        }
    }
    Ok(())
}

/// The real dir for `rel` if it exists and resolves inside root (no `..`, no symlink escape).
fn safe_dir(root: &Path, rel: &Path) -> Result<Option<PathBuf>> {
    if rel.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
        bail!("unsafe path in layer: {}", rel.display());
    }
    match root.join(rel).canonicalize() {
        Ok(p) if p.starts_with(root) && p.is_dir() => Ok(Some(p)),
        Ok(p) if !p.starts_with(root) => bail!("layer path escapes rootfs: {}", rel.display()),
        _ => Ok(None),
    }
}

fn remove(p: &Path) -> Result<()> {
    match p.symlink_metadata() {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p)?,
        Ok(_) => fs::remove_file(p)?,
        Err(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_references() {
        let p = |r| parse_ref(r);
        assert_eq!(p("alpine"), ("registry-1.docker.io".into(), "library/alpine".into(), "latest".into()));
        assert_eq!(p("nginx:1.27"), ("registry-1.docker.io".into(), "library/nginx".into(), "1.27".into()));
        assert_eq!(p("ghcr.io/a/b:v1"), ("ghcr.io".into(), "a/b".into(), "v1".into()));
        assert_eq!(p("localhost:5000/x"), ("localhost:5000".into(), "x".into(), "latest".into()));
        assert_eq!(p("user/app@sha256:ab"), ("registry-1.docker.io".into(), "user/app".into(), "sha256:ab".into()));
    }

    fn layer(dir: &Path, build: impl FnOnce(&mut tar::Builder<File>)) -> File {
        let path = dir.join(format!("layer{}.tar", fs::read_dir(dir).unwrap().count()));
        let mut b = tar::Builder::new(File::create(&path).unwrap());
        build(&mut b);
        b.finish().unwrap();
        File::open(path).unwrap()
    }

    fn file(b: &mut tar::Builder<File>, path: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append_data(&mut h, path, data).unwrap();
    }

    #[test]
    fn whiteouts_hide_lower_layers_only() {
        let tmp = std::env::temp_dir().join(format!("fastcon-test-{}", std::process::id()));
        let (root, blobs) = (tmp.join("root"), tmp.join("blobs"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&blobs).unwrap();

        let mut l1 = layer(&blobs, |b| {
            file(b, "keep", b"1");
            file(b, "gone", b"1");
            file(b, "opq/old", b"1");
        });
        apply_layer(&root, &mut l1, false, false).unwrap();
        let mut l2 = layer(&blobs, |b| {
            file(b, ".wh.gone", b"");
            file(b, "opq/new", b"2"); // same layer as the opaque marker: must survive
            file(b, "opq/.wh..wh..opq", b"");
        });
        apply_layer(&root, &mut l2, false, false).unwrap();

        assert!(root.join("keep").exists());
        assert!(!root.join("gone").exists());
        assert!(!root.join("opq/old").exists());
        assert_eq!(fs::read(root.join("opq/new")).unwrap(), b"2");
        assert!(!root.join(".wh.gone").exists());

        // A whiteout must not reach outside the rootfs through a symlinked dir.
        std::os::unix::fs::symlink(&blobs, root.join("link")).unwrap();
        let mut l3 = layer(&blobs, |b| file(b, "link/.wh.layer0.tar", b""));
        assert!(apply_layer(&root, &mut l3, false, false).is_err());
        assert!(blobs.join("layer0.tar").exists());
        fs::remove_dir_all(tmp).unwrap();
    }
}
