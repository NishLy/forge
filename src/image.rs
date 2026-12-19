//! OCI / Docker registry pull: manifest (+ index for multi-arch), config, layers unpacked into a flat
//! rootfs under the user's data dir. Every blob is sha256-checked before it is used.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

pub mod list;
pub mod push;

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
        .join("forge")
}

/// Where an image reference is unpacked: `config.json`, `rootfs/` and `ref`, the reference itself.
pub fn dir(reference: &str) -> PathBuf {
    dir_in(&data_dir().join("images"), reference)
}

/// Every reference has a directory of its own: a short simple name is the directory's too, any other gets a hash.
fn dir_in(images: &Path, reference: &str) -> PathBuf {
    let flat = reference.replace(['/', ':', '@'], "_");
    let simple = flat.len() <= 100 && flat.starts_with(|c: char| c.is_ascii_alphanumeric()) && !flat.contains('_') && !list::half_pulled(&flat);
    // Before there was a hash, `org/app_api` and `org/app/api` had the same directory; it is whose `ref` it holds.
    if simple || flat.len() <= 255 && fs::read_to_string(images.join(&flat).join("ref")).is_ok_and(|r| r == reference) {
        return images.join(flat);
    }
    let start: String = flat.chars().filter(char::is_ascii_graphic).take(100).collect();
    let hash: String = Sha256::digest(reference).iter().take(8).map(|b| format!("{b:02x}")).collect();
    images.join(format!("{start}~{hash}"))
}

/// Use the local copy if present, else pull.
pub fn get(reference: &str, force_pull: bool) -> Result<Image> {
    let dir = dir(reference);
    if force_pull || !dir.join("config.json").exists() {
        let _lock = lock(&dir)?;
        // Another forge may have pulled it while we waited.
        if force_pull || !dir.join("config.json").exists() {
            pull_in_userns(reference, &dir)?;
        }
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

/// Held while an image's directory is made, replaced or deleted.
pub fn lock(dir: &Path) -> Result<File> {
    let locks = data_dir().join("locks");
    fs::create_dir_all(&locks)?;
    let f = File::create(locks.join(dir.file_name().unwrap_or_default()))?;
    f.lock()?;
    Ok(f)
}

/// A free name beside the image `dest`, to make its successor or delete it under. Call with its lock held: what has
/// such a name already was left by a killed pull or by `publish`, and goes unless a container may run from it.
pub fn aside(dest: &Path) -> Result<PathBuf> {
    let prefix = format!("{}.tmp", dest.file_name().unwrap_or_default().to_string_lossy());
    if !list::in_use(dest) {
        let siblings = fs::read_dir(dest.parent().unwrap_or(dest)).into_iter().flatten().flatten();
        let old: Vec<PathBuf> = siblings
            .filter(|e| e.file_name().to_str().and_then(|n| n.strip_prefix(&prefix)).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
            .map(|e| e.path())
            .collect();
        if !old.is_empty() {
            list::remove_trees(&old)?;
        }
    }
    (std::process::id()..).map(|n| dest.with_file_name(format!("{prefix}{n}"))).find(|p| !p.exists()).context("no free name")
}

/// Put `new` (named by `aside`) in the place of the image `dest`, with its lock held.
pub fn publish(new: &Path, dest: &Path) -> Result<()> {
    if !dest.exists() {
        return Ok(fs::rename(new, dest)?);
    }
    // Swapped in one step, so a container that starts now finds one or the other.
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_encoded_bytes());
    let (from, to) = (c(new)?, c(dest)?);
    if unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_EXCHANGE) } != 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("replace {}", dest.display()));
    }
    // `new` is the old one now. Its containers still name `dest` as their lower directory; while there are any, the
    // files stay until the next pull, build or `rmi` of this image (`aside`).
    if list::in_use(dest) { Ok(()) } else { list::remove_tree(new) }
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
    /// `https://host[:port]`, or `http://` for a registry on this machine.
    base: String,
    repo: String,
    /// Token scope actions: `pull` or `pull,push`.
    actions: &'static str,
    /// base64 `user:password`, sent only when the registry asks for credentials.
    basic: Option<String>,
    /// The Authorization header once logged in.
    auth: Option<String>,
}

impl Registry {
    fn new(registry: &str, repo: String, actions: &'static str) -> Registry {
        let host = registry.rsplit_once(':').map_or(registry, |(h, _)| h);
        // Like docker and podman: a registry on this machine speaks plain http.
        let scheme = if matches!(host, "localhost" | "127.0.0.1") { "http" } else { "https" };
        let agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        Registry { agent, base: format!("{scheme}://{registry}"), repo, actions, basic: credentials(registry, actions), auth: None }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v2/{}/{path}", self.base, self.repo)
    }

    /// One request, logging in and retrying once if the registry answers 401.
    fn send(&mut self, method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<ureq::http::Response<ureq::Body>> {
        let mut resp = self.send_once(method, url, headers, body)?;
        if resp.status() != 401 || self.auth.is_some() {
            return Ok(resp);
        }
        let _ = resp.body_mut().with_config().limit(4096).read_to_string(); // an unread body costs the retry a new connection
        self.login(&resp)?;
        self.send_once(method, url, headers, body)
    }

    fn send_once(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<ureq::http::Response<ureq::Body>> {
        let mut req = ureq::http::Request::builder().method(method).uri(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        if let Some(a) = &self.auth {
            req = req.header("Authorization", a);
        }
        let resp = if matches!(method, "GET" | "HEAD") { self.agent.run(req.body(())?) } else { self.agent.run(req.body(body)?) };
        resp.with_context(|| format!("{method} {url}"))
    }

    fn get(&mut self, path: &str, accept: &str) -> Result<ureq::http::Response<ureq::Body>> {
        let url = self.url(path);
        let resp = self.send("GET", &url, &[("Accept", accept)], &[])?;
        expect(resp, 200, &format!("GET {url}"))
    }

    /// Basic credentials, or a bearer token from the realm named in WWW-Authenticate (anonymous without credentials).
    fn login(&mut self, resp: &ureq::http::Response<ureq::Body>) -> Result<()> {
        let header = resp.headers().get("www-authenticate").and_then(|h| h.to_str().ok()).unwrap_or("");
        if header.starts_with("Basic") {
            let basic = self.basic.as_ref().context(NO_CREDENTIALS)?;
            self.auth = Some(format!("Basic {basic}"));
            return Ok(());
        }
        let Some(params) = header.strip_prefix("Bearer ") else { bail!("unsupported auth: {header:?}") };
        let field = |k: &str| {
            params.split(',').find_map(|kv| kv.trim().strip_prefix(k)?.strip_prefix("=\"")?.strip_suffix('"'))
        };
        let realm = field("realm").context("auth realm missing")?;
        let mut req = self.agent.get(realm).query("scope", format!("repository:{}:{}", self.repo, self.actions));
        if let Some(service) = field("service") {
            req = req.query("service", service);
        }
        // Never send a password in clear text to a remote token server.
        if let Some(basic) = self.basic.as_ref().filter(|_| realm.starts_with("https://") || self.base.starts_with("http://")) {
            req = req.header("Authorization", &format!("Basic {basic}"));
        }
        let mut resp = expect(req.call()?, 200, "auth token request")?;
        let body: Value = serde_json::from_str(&resp.body_mut().read_to_string()?)?;
        let token = body["token"].as_str().or(body["access_token"].as_str()).context("no token in auth reply")?;
        self.auth = Some(format!("Bearer {token}"));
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

const NO_CREDENTIALS: &str = "registry wants credentials: `docker login` it, or (push) set FORGE_REGISTRY_USER and FORGE_REGISTRY_PASSWORD";

/// `resp` if it has status `want`, else an error with the registry's message.
fn expect(mut resp: ureq::http::Response<ureq::Body>, want: u16, what: &str) -> Result<ureq::http::Response<ureq::Body>> {
    let status = resp.status().as_u16();
    if status == want {
        return Ok(resp);
    }
    let msg = resp.body_mut().with_config().limit(4096).read_to_string().unwrap_or_default();
    let hint = if matches!(status, 401 | 403) { NO_CREDENTIALS } else { "" };
    bail!("{what}: HTTP {status} {}{hint}", msg.trim())
}

/// base64 `user:password` for `registry`: from FORGE_REGISTRY_USER/PASSWORD when pushing, else ~/.docker/config.json.
fn credentials(registry: &str, actions: &str) -> Option<String> {
    // Push only: one pair of env credentials would otherwise be offered to every registry we pull from, docker.io included.
    if actions.contains("push")
        && let (Ok(user), Ok(password)) = (std::env::var("FORGE_REGISTRY_USER"), std::env::var("FORGE_REGISTRY_PASSWORD"))
    {
        return Some(base64(format!("{user}:{password}").as_bytes()));
    }
    let dir = std::env::var_os("DOCKER_CONFIG").map(PathBuf::from).or_else(|| Some(Path::new(&std::env::var_os("HOME")?).join(".docker")))?;
    docker_auth(&fs::read_to_string(dir.join("config.json")).ok()?, registry)
}

/// `auths.<registry>.auth` of a docker config.json; keys may carry a scheme and path, as docker.io's does.
// shortcut: credsStore/credHelpers (Docker Desktop keychains) are not read, add them when someone uses one.
fn docker_auth(config: &str, registry: &str) -> Option<String> {
    let config: Value = serde_json::from_str(config).ok()?;
    let host = if registry == "registry-1.docker.io" { "index.docker.io" } else { registry };
    let (_, entry) = config["auths"].as_object()?.iter().find(|(key, _)| {
        key.trim_start_matches("https://").trim_start_matches("http://").split('/').next() == Some(host)
    })?;
    entry["auth"].as_str().filter(|a| !a.is_empty()).map(String::from)
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ABC[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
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
    let tmp = aside(dest)?;
    match unsafe { fork() }.context("fork")? {
        ForkResult::Child => {
            // Stop pulling if forge is killed; the next pull starts over from a clean tmp dir.
            let _ = nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGKILL);
            let r = crate::linux::enter_userns(nix::sched::CloneFlags::empty()).and_then(|owners| pull(reference, &tmp, owners));
            if let Err(e) = &r {
                eprintln!("forge: {e:#}");
            }
            std::process::exit(r.is_err() as i32);
        }
        ForkResult::Parent { child } => match waitpid(child, None) {
            // Out here, as the child's user namespace hides other containers.
            Ok(WaitStatus::Exited(_, 0)) => publish(&tmp, dest),
            _ => bail!("pull {reference} failed"),
        },
    }
}

/// Into `tmp`, which the caller renames, so a failed pull never leaves a half-unpacked image behind.
/// `owners`: keep each file's uid/gid; needs the full subuid mapping (`enter_userns` returned true).
fn pull(reference: &str, tmp: &Path, owners: bool) -> Result<()> {
    let (registry, repo, tag) = parse_ref(reference);
    let mut reg = Registry::new(&registry, repo, "pull");
    eprintln!("pulling {registry}/{}:{tag}", reg.repo);

    let pinned = tag.starts_with("sha256:").then_some(tag.as_str());
    let mut manifest = reg.json(&format!("manifests/{tag}"), MANIFEST_TYPES, pinned)?;
    if let Some(list) = manifest["manifests"].as_array() {
        let arch = oci_arch();
        // A 32-bit x86 image runs here too, when there is no other.
        let entry = [arch, if arch == "amd64" { "386" } else { arch }]
            .iter()
            .find_map(|a| list.iter().find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == *a))
            .with_context(|| format!("no linux/{arch} image in {reference}"))?;
        let digest = entry["digest"].as_str().context("index entry without digest")?;
        manifest = reg.json(&format!("manifests/{digest}"), MANIFEST_TYPES, Some(digest))?;
    }

    let rootfs = tmp.join("rootfs");
    fs::create_dir_all(&rootfs)?;
    let result = (|| -> Result<()> {
        let config_digest = manifest["config"]["digest"].as_str().context("manifest without config")?;
        let config = reg.json(&format!("blobs/{config_digest}"), "*/*", Some(config_digest))?;
        fs::write(tmp.join("config.json"), serde_json::to_vec(&config)?)?;
        fs::write(tmp.join("ref"), reference)?; // the directory name doesn't tell it

        let layers = manifest["layers"].as_array().context("manifest without layers")?;
        let mut jobs = Vec::new();
        for layer in layers {
            let digest = layer["digest"].as_str().context("layer without digest")?.to_string();
            let media = layer["mediaType"].as_str().unwrap_or("");
            let gzip = if media.ends_with("gzip") {
                true
            } else if media.ends_with("tar") {
                false
            } else {
                bail!("unsupported layer type {media}");
            };
            // Opened here, not by the downloads: they all use the same temporary name.
            jobs.push((digest, gzip, tempfile_in(tmp)?));
        }
        let blobs = download(reg, jobs);
        // Layers arrive in any order but must be applied in manifest order.
        let mut ready: Vec<_> = layers.iter().map(|_| None).collect();
        for next in 0..ready.len() {
            while ready[next].is_none() {
                let (i, blob) = blobs.recv().context("layer download stopped")?;
                ready[i] = Some(blob?);
            }
            let (digest, gzip, mut blob) = ready[next].take().unwrap();
            apply_layer(&rootfs, &mut blob, gzip, owners).with_context(|| format!("unpack {digest}"))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(tmp);
    }
    result
}

/// Layers downloaded at once, as docker does.
const DOWNLOADS: usize = 3;

/// A layer's digest, whether it is gzipped, and the file its blob goes into.
type Layer = (String, bool, File);

/// Download and verify `layers` in the background; each arrives with its index once complete.
/// Not joined, so a failed pull doesn't wait for the other downloads: they stop at their next send.
fn download(reg: Registry, layers: Vec<Layer>) -> mpsc::Receiver<(usize, Result<Layer>)> {
    let (tx, rx) = mpsc::channel();
    let total = layers.len();
    let reg = Arc::new(reg);
    let queue = Arc::new(Mutex::new(layers.into_iter().enumerate()));
    for _ in 0..DOWNLOADS.min(total) {
        let (tx, reg, queue) = (tx.clone(), reg.clone(), queue.clone());
        std::thread::spawn(move || {
            loop {
                let Some((i, (digest, gzip, mut blob))) = queue.lock().unwrap().next() else { break };
                eprintln!("  layer {}/{total} {digest}", i + 1);
                let result = fetch(&reg, &digest, &mut blob).map(|()| (digest, gzip, blob));
                if tx.send((i, result)).is_err() {
                    break;
                }
            }
        });
    }
    rx
}

/// One blob into `out`, digest checked. The manifest and config requests have already logged in.
fn fetch(reg: &Registry, digest: &str, out: &mut File) -> Result<()> {
    let url = reg.url(&format!("blobs/{digest}"));
    let mut body = expect(reg.send_once("GET", &url, &[("Accept", "*/*")], &[])?, 200, &format!("GET {url}"))?;
    let mut hasher = Sha256::new();
    io::copy(&mut body.body_mut().as_reader(), &mut HashWriter(out, &mut hasher)).with_context(|| format!("GET {url}"))?;
    verify(digest, &hasher.finalize())
}

/// This machine's architecture as OCI names it.
pub fn oci_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        a => a,
    }
}

fn tempfile_in(dir: &Path) -> Result<File> {
    let path = dir.join("blob.tmp");
    let f = File::options().read(true).write(true).create(true).truncate(true).open(&path)?;
    fs::remove_file(&path)?; // unlinked: disappears on drop
    Ok(f)
}

struct HashWriter<'a, W>(W, &'a mut Sha256);
impl<W: Write> Write for HashWriter<'_, W> {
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
        // Refuses `..` and paths escaping through symlinks.
        if !entry.unpack_in(&root)? {
            bail!("unsafe path in layer: {}", path.display());
        }
        if kind.is_dir() {
            // Keep dirs writable for us, or later layers can't write into e.g. a 0555 dir.
            use std::os::unix::fs::PermissionsExt;
            let p = root.join(path.strip_prefix("/").unwrap_or(&path)); // `/etc` is the image's, as for unpack_in
            if let Ok(m) = p.symlink_metadata().map(|m| m.permissions().mode()) {
                fs::set_permissions(&p, fs::Permissions::from_mode(m | 0o700))?;
            }
        }
    }
    Ok(())
}

/// The real dir for `rel` if it exists and resolves inside root (no `..`, no symlink escape).
fn safe_dir(root: &Path, rel: &Path) -> Result<Option<PathBuf>> {
    let rel = rel.strip_prefix("/").unwrap_or(rel);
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

/// RFC 3339 UTC with nanoseconds, as image configs and CRI log lines have it; civil date from days after Howard Hinnant.
pub fn rfc3339(ns: i64) -> String {
    let (secs, nanos) = (ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000));
    let (days, sod) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{nanos:09}Z", sod / 3600, sod % 3600 / 60, sod % 60)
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

    #[test]
    fn every_reference_has_a_directory_of_its_own() {
        let images = std::env::temp_dir().join(format!("forge-test-dirs-of-refs-{}", std::process::id()));
        let name = |r: &str| dir_in(&images, r).strip_prefix(&images).unwrap().to_str().unwrap().to_string();
        let long = format!("ghcr.io/{}/app@sha256:{}", "a".repeat(200), "0".repeat(64));
        let refs = [
            "org/app_api", "org/app/api", "org_app_api", "org/app:api", "org:app/api", "localhost:5000/x", "localhost/5000/x", "alpine", "app.tmp5", "..", "", "a\n/é",
            &long, &long[1..], &format!("{long}1"), &"a".repeat(300), &"a".repeat(301),
        ];
        let names: std::collections::BTreeSet<_> = refs.iter().map(|r| name(r)).collect();
        assert_eq!(names.len(), refs.len(), "{names:?}");
        for n in &names {
            assert!(n.len() < 200 && n.is_ascii() && n != ".." && !n.contains(['/', ':', '\n']) && !list::half_pulled(n), "{n}");
        }
        assert_eq!(name("alpine"), "alpine");

        // An image from before is found where it is, but only by the reference it holds.
        fs::create_dir_all(images.join("org_app_api")).unwrap();
        fs::write(images.join("org_app_api/ref"), "org/app_api").unwrap();
        assert_eq!(name("org/app_api"), "org_app_api");
        assert!(["org/app/api", "org_app_api"].iter().all(|r| name(r) != "org_app_api"));
        fs::remove_dir_all(images).unwrap();
    }

    #[test]
    fn reads_docker_credentials() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!((base64(b"a").as_str(), base64(b"ab").as_str(), base64(b"").as_str()), ("YQ==", "YWI=", ""));
        let config = r#"{"auths": {
            "https://index.docker.io/v1/": {"auth": "aHViOnB3"},
            "localhost:5000": {"auth": "bG9jYWw6cHc="},
            "ghcr.io": {}
        }}"#;
        assert_eq!(docker_auth(config, "registry-1.docker.io").as_deref(), Some("aHViOnB3"));
        assert_eq!(docker_auth(config, "localhost:5000").as_deref(), Some("bG9jYWw6cHc="));
        assert_eq!(docker_auth(config, "ghcr.io"), None);
        assert_eq!(docker_auth(config, "localhost"), None);
        assert_eq!(docker_auth("not json", "ghcr.io"), None);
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
        let tmp = std::env::temp_dir().join(format!("forge-test-{}", std::process::id()));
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

    /// A directory entry under exactly this name: `Builder` would refuse or clean it.
    fn raw_dir(b: &mut tar::Builder<File>, name: &str, mode: u32) {
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(mode);
        h.set_cksum();
        b.append(&h, io::empty()).unwrap();
    }

    #[test]
    fn directory_entries_stay_inside_the_rootfs() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("forge-test-dirs-{}", std::process::id()));
        let (root, blobs, victim) = (tmp.join("root"), tmp.join("blobs"), tmp.join("victim"));
        for d in [&root, &blobs, &victim] {
            fs::create_dir_all(d).unwrap();
        }
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o500)).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        std::os::unix::fs::symlink(&victim, root.join("x")).unwrap();
        for name in ["../root/x", "../victim", "x"] {
            let mut l = layer(&blobs, |b| raw_dir(b, name, 0o755));
            assert!(apply_layer(&root, &mut l, false, false).is_err(), "{name}");
            assert_eq!(mode(&victim), 0o500, "{name}");
        }

        // Absolute names are the image's own; `victim` exists on the host under the same one.
        let abs = victim.display().to_string();
        let mut l = layer(&blobs, |b| {
            raw_dir(b, "./", 0o755);
            raw_dir(b, "/etc", 0o555);
            raw_dir(b, &abs, 0o555);
        });
        apply_layer(&root, &mut l, false, false).unwrap();
        assert_eq!((mode(&root.join("etc")), mode(&victim)), (0o755, 0o500));
        assert_eq!(mode(&root.join(abs.trim_start_matches('/'))), 0o755);
        fs::remove_dir_all(tmp).unwrap();
    }

    /// Pull three layers that overwrite the same file from a fake registry; the first is served last.
    fn pull_fake(name: &str, corrupt: bool) -> (Result<()>, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-pull-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("blobs")).unwrap();
        let sha = |b: &[u8]| format!("sha256:{}", Sha256::digest(b).iter().map(|b| format!("{b:02x}")).collect::<String>());
        let mut blobs: Vec<Vec<u8>> = ["1", "2", "3"]
            .iter()
            .map(|v| {
                let mut data = Vec::new();
                layer(&tmp.join("blobs"), |b| file(b, "version", v.as_bytes())).read_to_end(&mut data).unwrap();
                data
            })
            .collect();
        let config = b"{}".to_vec();
        let layers: Vec<Value> = blobs
            .iter()
            .map(|b| serde_json::json!({"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": sha(b)}))
            .collect();
        let manifest = serde_json::json!({"config": {"digest": sha(&config)}, "layers": layers}).to_string().into_bytes();
        let mut replies = vec![("/manifests/v1".to_string(), manifest), (sha(&config), config)];
        replies.extend(blobs.iter().map(|b| (sha(b), b.clone())));
        if corrupt {
            blobs[1][600] ^= 1; // still a readable tar: only the digest gives it away
            replies[3].1 = blobs[1].clone();
        }

        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let serving = server.clone();
        let thread = std::thread::spawn(move || {
            let mut first = None;
            let mut layers = 0;
            for req in serving.incoming_requests() {
                let i = replies.iter().position(|(path, _)| req.url().ends_with(path.as_str())).unwrap();
                let body = tiny_http::Response::from_data(replies[i].1.clone());
                layers += usize::from(i >= 2);
                if i == 2 {
                    first = Some((req, body)); // answered only once the other two layers have been
                } else {
                    req.respond(body).unwrap();
                }
                if layers == 3 && let Some((req, body)) = first.take() {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let _ = req.respond(body);
                }
            }
        });
        let result = pull(&format!("127.0.0.1:{port}/app:v1"), &tmp.join("image"), false);
        server.unblock();
        thread.join().unwrap();
        (result, tmp)
    }

    #[test]
    fn layers_downloaded_out_of_order_are_unpacked_in_order() {
        let (result, tmp) = pull_fake("order", false);
        result.unwrap();
        assert_eq!(fs::read(tmp.join("image/rootfs/version")).unwrap(), b"3");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn a_corrupt_layer_fails_the_pull_and_leaves_nothing() {
        let (result, tmp) = pull_fake("corrupt", true);
        assert!(format!("{:#}", result.unwrap_err()).contains("digest mismatch"));
        let left: Vec<_> = fs::read_dir(&tmp).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["blobs"]);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn formats_times() {
        assert_eq!(super::rfc3339(0), "1970-01-01T00:00:00.000000000Z");
        assert_eq!(super::rfc3339(1_475_713_029_669_794_202), "2016-10-06T00:17:09.669794202Z");
        assert_eq!(super::rfc3339(951_782_400_000_000_007), "2000-02-29T00:00:00.000000007Z");
    }
}
