//! Builds a Dockerfile into a local image. Every step that changes files is a layer in `layers/<id>/`:
//! `fs/` holds only what the step changed. The step's key covers everything it depends on, so the same step is
//! never run twice: it is the id, or for a `RUN`, `<key>.run` links to the last one's layer. Builds run at the
//! same time, so a layer is never replaced. Only stages the last one needs are built. The finished image is hard-linked
//! together from its layers. `layers/caches/` outlives the steps: compiler and download caches. What a `RUN` finds
//! there can change what it makes, so caches, and with them the layers of `RUN`s, belong to one project directory.
//! Only a mount that names its cache with `id=` shares it with every project that uses the name.

use super::DockerArgs;
use super::cache::{Cache, hex};
use super::dockerfile::{Dockerfile, Instr, json, parse, words};
use super::step::{CACHE_MOUNT, Ignore, Op, Source, Work, expand};
use crate::image::{self, data_dir, list};
use crate::orch::{Member, Net, Policy, net_addr};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Instant, SystemTime};

const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// A stage so far: its files are `layers` (lowest first) on `base`, or on nothing.
#[derive(Clone, Default)]
struct State {
    /// Stands for the files: the same id means the same layers.
    id: String,
    layers: Vec<String>,
    base: Option<PathBuf>,
    env: Vec<(String, String)>,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    workdir: String,
    user: String,
    labels: BTreeMap<String, String>,
    ports: BTreeSet<String>,
}

impl State {
    fn lower(&self) -> String {
        let base = self.base.as_ref().map_or("empty".into(), |b| b.display().to_string());
        self.layers.iter().rev().map(|l| format!("{l}/fs")).chain([base]).collect::<Vec<_>>().join(":")
    }

    fn set_env(&mut self, k: String, v: String) {
        match self.env.iter_mut().find(|e| e.0 == k) {
            Some(e) => e.1 = v,
            None => self.env.push((k, v)),
        }
    }

    fn env(&self, name: &str) -> Option<&str> {
        self.env.iter().find(|e| e.0 == name).map(|e| e.1.as_str())
    }

    /// The image config this stage gives, in the OCI form `image::get` reads.
    fn config(&self) -> Value {
        json!({
            "architecture": image::oci_arch(),
            "os": "linux",
            "config": {
                "Env": self.env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
                "Entrypoint": self.entrypoint,
                "Cmd": self.cmd,
                "WorkingDir": self.workdir,
                "User": self.user,
                "Labels": self.labels,
                "ExposedPorts": self.ports.iter().map(|p| (p.clone(), json!({}))).collect::<BTreeMap<_, _>>(),
            },
        })
    }
}

struct Builder<'a> {
    root: &'a Path,
    dir: PathBuf,
    opts: &'a DockerArgs,
    file: Dockerfile,
    ignore: Ignore,
    hashes: Cache,
    build_args: BTreeMap<String, String>,
    used_args: BTreeSet<String>,
    done: BTreeMap<usize, State>,
    net: Option<Net>,
    /// Where `RUN` finds its caches: kept, or with `no_cache` thrown away after the build.
    caches: PathBuf,
    ran: u32,
    cached: u32,
}

fn layers_dir() -> PathBuf {
    data_dir().join("layers")
}

/// Length-prefixed, so ("ab", "c") and ("a", "bc") differ.
fn digest<S: AsRef<str>>(fields: impl IntoIterator<Item = S>) -> String {
    let mut h = Sha256::new();
    for f in fields {
        h.update((f.as_ref().len() as u64).to_le_bytes());
        h.update(f.as_ref());
    }
    hex(&h.finalize())
}

/// Builds `root`'s Dockerfile; gives the image's reference and an id that changes when its content does.
pub fn build(root: &Path, opts: &DockerArgs) -> Result<(String, String)> {
    if let Some(t) = opts.tag.as_ref().filter(|t| !valid_name(t)) {
        bail!("--tag {t:?}: want a name such as myapp or ghcr.io/me/app:v1");
    }
    let dir = layers_dir();
    fs::create_dir_all(dir.join("empty"))?;
    fs::create_dir_all(dir.join("caches"))?;
    let lock = File::create(dir.join("lock"))?;
    lock.lock_shared()?; // cleaning up waits until no build needs its layers
    let ran;
    let result = {
        let text = fs::read_to_string(root.join("Dockerfile")).context("read Dockerfile")?;
        let ignore = fs::read_to_string(root.join(".dockerignore")).unwrap_or_default();
        let caches = if opts.no_cache { dir.join(format!("tmp-caches-{}", std::process::id())) } else { dir.join("caches") };
        let mut b = Builder {
            root,
            opts,
            file: parse(&text).context("Dockerfile")?,
            ignore: Ignore::parse(&ignore),
            hashes: Cache::open(&super::cache_dir(), root)?,
            build_args: BTreeMap::new(),
            used_args: BTreeSet::new(),
            done: BTreeMap::new(),
            net: None,
            caches,
            ran: 0,
            cached: 0,
            dir,
        };
        for a in &opts.args {
            let (k, v) = a.split_once('=').with_context(|| format!("--build-arg {a}: want NAME=VALUE"))?;
            b.build_args.insert(k.into(), v.into());
        }
        let result = b.image();
        b.hashes.save_stats()?;
        ran = b.ran > 0;
        result
    };
    drop(lock);
    if ran && let Err(e) = clean(Some(limit())) {
        eprintln!("forge: clean up the build cache: {e:#}"); // the build itself is fine
    }
    result
}

/// Copies `root/rootfs`, what the steps of a service's build made, to an image named after its content.
pub fn from_rootfs(root: &Path) -> Result<String> {
    let hashes = Cache::open(&super::cache_dir(), root)?;
    let mut fields = vec!["rootfs".to_string()];
    let mut todo = vec!["rootfs".to_string()];
    while let Some(rel) = todo.pop() {
        let path = root.join(&rel);
        let meta = if rel == "rootfs" { fs::metadata(&path)? } else { path.symlink_metadata()? };
        // What only the container's users may read is known by its size and time.
        let stat = || format!("{} {}.{}", meta.len(), meta.mtime(), meta.mtime_nsec());
        let content = if meta.is_symlink() {
            fs::read_link(&path)?.to_string_lossy().into_owned()
        } else if meta.is_file() {
            hashes.hash(&rel).unwrap_or_else(|_| stat())
        } else if let Ok(entries) = fs::read_dir(&path) {
            let mut names = entries.map(|e| e?.file_name().into_string().map_err(|n| anyhow::anyhow!("{}/{}: name is not UTF-8", path.display(), n.to_string_lossy()))).collect::<Result<Vec<_>>>()?;
            names.sort();
            todo.extend(names.into_iter().map(|n| format!("{rel}/{n}")));
            String::new()
        } else {
            stat()
        };
        fields.extend([rel, format!("{:o}", meta.mode()), content]);
    }
    hashes.save_stats()?;
    let id = digest(fields);
    let prefix = default_name(root);
    let name = format!("{prefix}:{}", &id[..12]);
    let dest = image::dir(&name);
    let lock = image::lock(&dest)?;
    if let Ok(config) = File::options().append(true).open(dest.join("config.json")) {
        config.set_modified(SystemTime::now())?; // last use
    } else {
        let new = image::aside(&dest)?;
        let files = new.join("rootfs");
        fs::create_dir_all(&files)?;
        let filled = (|| {
            // As the container's root, who may read all of it.
            let copied = Command::new(std::env::current_exe()?).args(["unshare", "--", "cp", "-a", "--"]).args([&root.join("rootfs/."), &files]).status()?;
            if !copied.success() {
                bail!("could not copy {}", root.join("rootfs").display());
            }
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64);
            let config = json!({"config": {"Env": [format!("PATH={PATH}")]}, "created": image::rfc3339(now)});
            fs::write(new.join("ref"), &name)?;
            fs::write(new.join("config.json"), config.to_string())?;
            image::publish(&new, &dest)
        })();
        if let Err(e) = filled {
            let _ = list::remove_tree(&new);
            return Err(e);
        }
    }
    drop(lock);
    remove_old(&prefix);
    Ok(name)
}

impl Builder<'_> {
    fn image(&mut self) -> Result<(String, String)> {
        let count = self.file.stages.len();
        let wanted = match &self.opts.target {
            None => count - 1,
            Some(t) => self.find_stage(t, count).with_context(|| {
                let names: Vec<_> = self.file.stages.iter().filter_map(|s| s.name.as_deref()).collect();
                format!("--target {t:?}: no such stage; the Dockerfile has {count}, named: {}", if names.is_empty() { "none".into() } else { names.join(", ") })
            })?,
        };
        let state = self.stage(wanted)?;
        for k in self.build_args.keys().filter(|k| !self.used_args.contains(*k)) {
            eprintln!("forge: warning: no ARG {k} in the Dockerfile");
        }
        let mut config = state.config();
        let id = digest(["image", &state.id, &config.to_string()]);
        config["forge_build"] = json!(id);
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64);
        config["created"] = json!(image::rfc3339(now)); // not in the id: the same content is the same image
        let prefix = default_name(self.root);
        let name = self.opts.tag.clone().unwrap_or_else(|| format!("{prefix}:{}", &id[..12]));
        let dest = image::dir(&name);
        let lock = image::lock(&dest)?;
        let current = fs::read(dest.join("config.json")).ok().and_then(|c| serde_json::from_slice::<Value>(&c).ok());
        if current.is_some_and(|c| c["forge_build"] == json!(id)) {
            File::options().append(true).open(dest.join("config.json"))?.set_modified(SystemTime::now())?;
        } else {
            self.assemble(&state, &name, &dest, &config)?;
        }
        drop(lock);
        if self.opts.tag.is_none() {
            remove_old(&prefix);
        }
        println!("{} steps: {} built, {} cached", self.ran + self.cached, self.ran, self.cached);
        Ok((name, id))
    }

    fn assemble(&mut self, state: &State, name: &str, dest: &Path, config: &Value) -> Result<()> {
        if list::in_use(dest) {
            bail!("image {name} is in use by a running container; stop it first, or build under another name");
        }
        let new = image::aside(dest)?;
        fs::create_dir_all(&new)?;
        let op = Op::Flatten { base: state.base.clone(), layers: state.layers.iter().map(|l| PathBuf::from(format!("{l}/fs"))).collect() };
        let filled = self.run_step(&Work { lower: String::new(), out: new.join("rootfs"), op }).and_then(|_| {
            fs::write(new.join("ref"), name)?;
            Ok(fs::write(new.join("config.json"), config.to_string())?)
        });
        if filled.is_err() {
            let _ = list::remove_tree(&new);
            return filled;
        }
        image::publish(&new, dest)
    }

    /// Stage `n`, after the stages it needs.
    fn stage(&mut self, n: usize) -> Result<State> {
        if let Some(s) = self.done.get(&n) {
            return Ok(s.clone());
        }
        let mut globals = BTreeMap::new();
        for i in std::mem::take(&mut self.file.args) {
            self.declare(&i, &BTreeMap::new(), &mut globals)?;
            self.file.args.push(i);
        }
        let (line, from, platform) = {
            let s = &self.file.stages[n];
            (s.line, s.from.clone(), s.platform.clone())
        };
        let at = || format!("Dockerfile line {line}: FROM {from}");
        let var = |k: &str| globals.get(k).cloned().or_else(|| platform_arg(k));
        let expand = |s: &str| anyhow::Ok(words(s, &var)?.join(" "));
        let here = platform_arg("TARGETPLATFORM").unwrap();
        if let Some(p) = platform
            && expand(&p)? != here
        {
            bail!("{}: --platform={p} is not supported, forge builds for this machine ({here})", at());
        }
        let source = expand(&from).with_context(at)?;
        let mut state = match self.find_stage(&source, n) {
            Some(earlier) => self.stage(earlier)?,
            None => base_state(&source).with_context(at)?,
        };
        let mut args = BTreeMap::new();
        let mut cmd_set = false;
        for i in std::mem::take(&mut self.file.stages[n].instrs) {
            let label = format!("{} {}", i.name, i.rest);
            self.instr(n, &i, &globals, &mut args, &mut state, &mut cmd_set).map_err(|e| {
                // A stage this one needs has already said where.
                if e.to_string().starts_with("Dockerfile line") { e } else { e.context(format!("Dockerfile line {}: {}", i.line, short(&label))) }
            })?;
        }
        self.done.insert(n, state.clone());
        Ok(state)
    }

    /// An earlier stage, by name or (only for `COPY --from`, but no image is called `0`) number.
    fn find_stage(&self, name: &str, before: usize) -> Option<usize> {
        let by_name = self.file.stages[..before].iter().rposition(|s| s.name.as_deref() == Some(&name.to_ascii_lowercase()));
        by_name.or_else(|| name.parse().ok().filter(|n| *n < before))
    }

    /// `ARG NAME[=DEFAULT]…`: the value is --build-arg's, else the default, else the one from before `FROM`.
    fn declare(&mut self, i: &Instr, globals: &BTreeMap<String, String>, args: &mut BTreeMap<String, String>) -> Result<()> {
        no_flags(i)?;
        let known = args.clone();
        for w in words(&i.rest, &|k| known.get(k).cloned())? {
            let (k, default) = w.split_once('=').map_or((w.as_str(), None), |(k, v)| (k, Some(v.to_string())));
            self.used_args.insert(k.to_string());
            if let Some(v) = self.build_args.get(k).cloned().or(default).or_else(|| globals.get(k).cloned()).or_else(|| platform_arg(k)) {
                args.insert(k.to_string(), v);
            }
        }
        Ok(())
    }

    fn instr(&mut self, n: usize, i: &Instr, globals: &BTreeMap<String, String>, args: &mut BTreeMap<String, String>, state: &mut State, cmd_set: &mut bool) -> Result<()> {
        let (env, known) = (state.env.clone(), args.clone());
        let var = move |k: &str| env.iter().find(|e| e.0 == k).map(|e| e.1.clone()).or_else(|| known.get(k).cloned());
        if !matches!(i.name.as_str(), "RUN" | "COPY" | "ADD") {
            no_flags(i)?;
        }
        match i.name.as_str() {
            "ARG" => self.declare(i, globals, args)?,
            "ENV" => pairs(&i.rest, &var)?.into_iter().for_each(|(k, v)| state.set_env(k, v)),
            "LABEL" => state.labels.extend(pairs(&i.rest, &var)?),
            "EXPOSE" => state.ports.extend(words(&i.rest, &var)?.into_iter().map(|p| if p.contains('/') { p } else { format!("{p}/tcp") })),
            "USER" => state.user = one(&i.rest, &var)?,
            "CMD" => {
                state.cmd = command(&i.rest);
                *cmd_set = true;
            }
            "ENTRYPOINT" => {
                state.entrypoint = command(&i.rest);
                if !*cmd_set {
                    state.cmd.clear(); // the base image's CMD was meant for its own entrypoint
                }
            }
            "WORKDIR" => {
                state.workdir = absolute(&state.workdir, &words(&i.rest, &var)?.join(" "));
                let key = digest(["mkdir", &state.id, &state.workdir, &state.user]);
                let op = Op::Mkdir { path: state.workdir.clone(), owner: state.user.clone() };
                self.layer(state, &format!("WORKDIR {}", state.workdir), key, |_| Ok(op))?;
            }
            "RUN" => self.run(i, &var, args, state)?,
            "COPY" | "ADD" => self.copy(n, i, &var, state)?,
            other => bail!("{other} is not supported"),
        }
        Ok(())
    }

    /// Reuses the layer for `key`, or makes it.
    fn layer(&mut self, state: &mut State, label: &str, key: String, op: impl FnOnce(&mut Self) -> Result<Op>) -> Result<()> {
        let short_id = |id: &str| id[..32].to_string(); // to fit many layers in the kernel's one page of mount options
        let link = self.dir.join(format!("{}.run", short_id(&key)));
        let name = fs::read_link(&link).ok().and_then(|l| l.into_os_string().into_string().ok()).unwrap_or_else(|| short_id(&key));
        let home = self.dir.join(&name);
        let label = short(label);
        if !self.opts.no_cache
            && let Ok(id) = fs::read_to_string(home.join("id"))
        {
            File::options().append(true).open(home.join("id"))?.set_modified(SystemTime::now())?; // last use
            println!(" cached {label}");
            self.cached += 1;
            state.id = id;
            state.layers.push(name);
            return Ok(());
        }
        let start = Instant::now();
        let op = op(self)?;
        // A command can give other files the second time. Then what was built on the first ones is stale,
        // so what follows builds on this very layer, not on its key.
        let id = match &op {
            Op::Run { .. } => digest([key.as_str(), &format!("{:?} {}", SystemTime::now(), std::process::id())]),
            _ => key,
        };
        let run = matches!(op, Op::Run { .. });
        if run {
            println!("    run {label}");
        }
        let tmp = self.dir.join(format!("tmp-{}-{}", std::process::id(), self.ran));
        fs::create_dir_all(&tmp)?;
        if let Err(e) = self.run_step(&Work { lower: state.lower(), out: tmp.clone(), op }) {
            let _ = list::remove_tree(&tmp);
            return Err(e);
        }
        fs::write(tmp.join("id"), &id)?;
        let name = short_id(&id);
        let home = self.dir.join(&name);
        if home.exists() && !home.join("id").exists() {
            fs::rename(&home, tmp.with_extension("old"))?; // disowned by `copy`; `clean` deletes it
        }
        if let Err(e) = fs::rename(&tmp, &home) {
            // The same files are there already, and another build may be using them.
            if !home.join("id").exists() {
                return Err(e.into());
            }
            list::remove_tree(&tmp)?;
        }
        if run {
            let new = tmp.with_extension("run");
            std::os::unix::fs::symlink(&name, &new)?;
            fs::rename(&new, &link)?;
        }
        println!("  built {label} ({:.1}s)", start.elapsed().as_secs_f64());
        self.ran += 1;
        state.id = id;
        state.layers.push(name);
        Ok(())
    }

    fn run_step(&mut self, work: &Work) -> Result<()> {
        let mut child = Command::new(std::env::current_exe()?).arg("build-step").current_dir(&self.dir).stdin(Stdio::piped()).spawn().context("start build step")?;
        let sent = (|| {
            if let (Op::Run { net: Some((_, addr)), .. }, Some(net)) = (&work.op, &mut self.net) {
                // The step waits for its work, so the firewall knows it before it joins the network.
                let m = Member { name: "build".into(), service: "build".into(), run_pid: child.id(), addr: *addr, serving: false };
                net.update(&[m], &BTreeMap::from([("build".into(), Policy { internet: true, ..Policy::default() })]))?;
            }
            let mut stdin = child.stdin.take().context("step stdin")?;
            Ok(stdin.write_all(&serde_json::to_vec(work)?)?)
        })();
        if sent.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        sent.and_then(|()| if status.success() { Ok(()) } else { bail!("failed ({status})") })
    }

    fn run(&mut self, i: &Instr, var: &dyn Fn(&str) -> Option<String>, args: &BTreeMap<String, String>, state: &mut State) -> Result<()> {
        let project = digest([self.root.to_string_lossy()]);
        let mut mounts = vec![];
        for (k, v) in &i.flags {
            if k != "mount" {
                bail!("RUN --{k} is not supported");
            }
            mounts.push(CacheMount::parse(&one(v, var)?, &state.workdir, &project)?);
        }
        let mut env: Vec<(String, String)> = args.iter().filter(|(k, _)| state.env(k).is_none()).map(|(k, v)| (k.clone(), v.clone())).collect();
        env.extend(state.env.iter().cloned());
        let cmd = command(&i.rest);
        let key = digest(
            ["run", &project, &state.id, &state.user, &state.workdir, &cmd.len().to_string()]
                .into_iter()
                .map(String::from)
                .chain(cmd.iter().cloned())
                .chain(env.iter().map(|(k, v)| format!("{k}={v}")))
                .chain(mounts.iter().map(|m| format!("mount {} {}", m.id, m.target))),
        );
        let label = format!("RUN {}", i.rest);
        let (user, workdir) = (state.user.clone(), state.workdir.clone());
        // Held while the step runs, for `sharing=locked`.
        let mut locks = vec![];
        self.layer(state, &label, key, |b| {
            let (defaults, default_env) = default_caches(&env, &user, &project);
            let leftovers = defaults.iter().map(|m| m.target.clone()).collect();
            let defaults = defaults.into_iter().filter(|d| !mounts.iter().any(|m| m.target == d.target)).collect::<Vec<_>>();
            let mut volumes = vec![];
            for m in mounts.iter().chain(&defaults) {
                let dir = b.caches.join(&digest([&m.id])[..32]);
                if !dir.join("data").exists() {
                    fs::create_dir_all(dir.join("data"))?;
                    // Any user of the image may write to it. Only now: a step may give it to another user.
                    fs::set_permissions(dir.join("data"), Permissions::from_mode(0o777))?;
                }
                let used = File::create(dir.join("id"))?; // its mtime is the last use
                (&used).write_all(m.id.as_bytes())?;
                if m.locked {
                    used.lock()?;
                    locks.push(used);
                }
                volumes.push((dir.join("data"), m.target.clone(), false));
            }
            if b.net.is_none() {
                b.net = Some(Net::start(&format!(".build-{}", std::process::id()), "build")?);
            }
            let net = b.net.as_ref().unwrap();
            volumes.extend(net.files().map(|(host, ctr)| (host.clone(), ctr.to_string(), true)));
            let env = default_env.into_iter().chain(env).map(|(k, v)| format!("{k}={v}")).collect();
            // An address of its own: the last step's is taken until the kernel has cleared its link away.
            Ok(Op::Run { cmd, env, user, workdir, volumes, net: Some((net.holder(), net_addr(2 + b.ran)?)), leftovers })
        })
    }

    fn copy(&mut self, n: usize, i: &Instr, var: &dyn Fn(&str) -> Option<String>, state: &mut State) -> Result<()> {
        let mut list = match json(&i.rest) {
            Some(l) => l.iter().map(|w| anyhow::Ok(words(w, var)?.join(" "))).collect::<Result<Vec<_>>>()?,
            None => words(&i.rest, var)?,
        };
        let dest = list.pop().filter(|_| !list.is_empty()).with_context(|| format!("want {} SOURCE… DEST", i.name))?;
        let (mut from, mut owner, mut mode) = (None, String::new(), None);
        for (k, v) in &i.flags {
            let v = words(v, var)?.join(" ");
            match k.as_str() {
                "from" if i.name == "COPY" => from = Some(v),
                "chown" => owner = v,
                "chmod" => mode = Some(u32::from_str_radix(&v, 8).ok().filter(|m| *m <= 0o7777).with_context(|| format!("--chmod={v}: want an octal mode such as 755"))?),
                "link" => {} // only about how layers are stored
                _ => bail!("{} --{k} is not supported", i.name),
            }
        }
        if i.name == "ADD" {
            for s in &list {
                if s.contains("://") || s.starts_with("git@") {
                    bail!("ADD from a URL is not supported; download it in a RUN");
                }
                let s = s.to_ascii_lowercase();
                if [".tar", ".tgz", ".txz", ".tbz2", ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"].iter().any(|e| s.ends_with(e)) {
                    bail!("ADD does not unpack archives here; COPY it and unpack it in a RUN");
                }
            }
        }
        let dest_is_dir = dest.ends_with('/') || matches!(dest.rsplit('/').next(), Some("." | ".."));
        let dest = absolute(&state.workdir, &dest);
        let (source, content, ignore) = match &from {
            None => (Source::Context(self.root.into()), self.content(&list)?, self.ignore.clone()),
            Some(from) => {
                let s = match self.find_stage(from, n) {
                    Some(earlier) => self.stage(earlier)?,
                    None => base_state(from)?,
                };
                // shortcut: keyed by the stage, not by the files taken from it, so a rebuilt stage that gives the same files still redoes what follows; hash the files if that costs too much.
                (Source::Stage(s.lower()), s.id, Ignore::default())
            }
        };
        let dir = if dest_is_dir { "dir" } else { "" };
        let mode_text = mode.map_or(String::new(), |m: u32| m.to_string());
        let key = digest(["copy", &state.id, &content, &dest, dir, &owner, &mode_text].into_iter().chain(list.iter().map(String::as_str)));
        let before = content;
        let label = format!("{} {}", i.name, i.rest);
        let name = key[..32].to_string();
        let ran = self.ran;
        let sources = list.clone();
        self.layer(state, &label, key, |_| Ok(Op::Copy { from: source, sources, ignore, dest, dest_is_dir, owner, mode }))?;
        if from.is_none() && self.ran > ran && self.content(&list)? != before {
            // An edit landed while copying: the layer must not be kept under the old files' key.
            fs::remove_file(self.dir.join(name).join("id"))?;
            bail!("files changed while they were copied; build again");
        }
        Ok(())
    }

    /// What `COPY` would take from the project: names, modes and contents.
    fn content(&self, sources: &[String]) -> Result<String> {
        let mut fields = vec![];
        for (rel, name) in expand(self.root, sources, &self.ignore)? {
            let dir = self.root.join(&rel).is_dir();
            let entries = if dir { self.ignore.walk(self.root, &rel)? } else { vec![rel.clone()] };
            fields.push(format!("source {} {dir}", name.to_string_lossy()));
            for e in entries {
                let path = self.root.join(&e);
                let meta = path.symlink_metadata()?;
                fields.push(if dir { e.strip_prefix(&rel)?.to_string_lossy().into_owned() } else { String::new() });
                fields.push(format!("{:o}", meta.mode()));
                fields.push(if meta.is_symlink() {
                    fs::read_link(&path)?.to_string_lossy().into_owned()
                } else if meta.is_file() {
                    self.hashes.hash(e.to_str().with_context(|| format!("{}: name is not UTF-8", path.display()))?)?
                } else {
                    String::new()
                });
            }
        }
        Ok(digest(fields))
    }
}

impl Drop for Builder<'_> {
    fn drop(&mut self) {
        if self.net.take().is_some() {
            let _ = fs::remove_dir_all(crate::orch::state_dir(&format!(".build-{}", std::process::id())));
        }
        if self.opts.no_cache && self.caches.exists() {
            let _ = list::remove_tree(&self.caches);
        }
    }
}

/// `scratch`, or a local or pulled image.
fn base_state(name: &str) -> Result<State> {
    let mut s = State { workdir: "/".into(), ..State::default() };
    if name.is_empty() {
        bail!("no image name (an ARG without a value?)");
    }
    if name == "scratch" {
        s.id = "scratch".into();
    } else {
        let img = image::get(name, false)?;
        s.id = hex(&Sha256::digest(fs::read(image::dir(name).join("config.json"))?)); // lists its layers' digests
        s.base = Some(img.rootfs);
        s.env = img.env.iter().filter_map(|e| e.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
        (s.entrypoint, s.cmd, s.workdir, s.user) = (img.entrypoint, img.cmd, img.workdir, img.user);
    }
    if s.env("PATH").is_none() {
        s.set_env("PATH".into(), PATH.into());
    }
    Ok(s)
}

fn platform_arg(name: &str) -> Option<String> {
    let arch = image::oci_arch();
    match name {
        "TARGETPLATFORM" | "BUILDPLATFORM" => Some(format!("linux/{arch}")),
        "TARGETOS" | "BUILDOS" => Some("linux".into()),
        "TARGETARCH" | "BUILDARCH" => Some(arch.into()),
        _ => None,
    }
}

struct CacheMount {
    /// `id=<name>`, or starts with the hash of the project it belongs to.
    id: String,
    target: String,
    locked: bool,
}

impl CacheMount {
    fn parse(text: &str, workdir: &str, project: &str) -> Result<CacheMount> {
        let fields: Vec<(&str, &str)> = text.split(',').map(|f| f.split_once('=').unwrap_or((f, ""))).collect();
        if !fields.contains(&("type", "cache")) {
            bail!("RUN --mount is only supported with type=cache");
        }
        let (mut id, mut target, mut locked) = (None, None, false);
        for (k, v) in fields {
            match k {
                "type" => {}
                "id" => id = Some(format!("id={v}")),
                "target" | "dst" | "destination" => target = Some(absolute(workdir, v)),
                "sharing" => locked = v != "shared",
                _ => bail!("RUN --mount=type=cache: {k} is not supported"),
            }
        }
        let target = target.filter(|t| t != "/").context("RUN --mount=type=cache needs a target")?;
        Ok(CacheMount { id: id.unwrap_or_else(|| format!("{project} {target}")), target, locked })
    }
}

/// Caches every `RUN` gets, whether the Dockerfile asks or not: what Go compiled, and what Go, Cargo, npm and
/// pip downloaded. They hold nothing a program needs at run time, so the image is the same without them.
fn default_caches(env: &[(String, String)], user: &str, project: &str) -> (Vec<CacheMount>, Vec<(String, String)>) {
    let get = |k: &str| env.iter().find(|e| e.0 == k).map(|e| e.1.as_str()).filter(|v| v.starts_with('/'));
    let cache = |target: String| CacheMount { id: format!("{project} forge {user} {target}"), target, locked: false };
    let mut mounts = vec![cache(CACHE_MOUNT.into())];
    // These sit inside directories of the image. Only root, who would own those anyway, gets them.
    if matches!(user.split(':').next(), Some("" | "root" | "0")) {
        let modules = get("GOMODCACHE").map(String::from).or_else(|| get("GOPATH").filter(|p| !p.contains(':')).map(|p| format!("{p}/pkg/mod")));
        mounts.extend(modules.map(|m| cache(format!("{m}/cache/download"))));
        if let Some(home) = get("CARGO_HOME") {
            mounts.extend(["registry/index", "registry/cache", "git/db"].map(|d| cache(format!("{home}/{d}"))));
        }
    }
    let dirs = [("GOCACHE", "go-build"), ("npm_config_cache", "npm"), ("PIP_CACHE_DIR", "pip")];
    (mounts, dirs.into_iter().map(|(k, d)| (k.into(), format!("{CACHE_MOUNT}/{d}"))).collect())
}

fn no_flags(i: &Instr) -> Result<()> {
    match i.flags.first() {
        Some((k, _)) => bail!("{} --{k} is not supported", i.name),
        None => Ok(()),
    }
}

fn command(rest: &str) -> Vec<String> {
    json(rest).unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into(), rest.into()])
}

fn one(text: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<String> {
    match &words(text, var)?[..] {
        [w] => Ok(w.clone()),
        w => bail!("want one value, got {w:?}"),
    }
}

/// `K=V K2=V2 …`, or the old `K the rest`.
fn pairs(rest: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<Vec<(String, String)>> {
    let (first, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if !first.contains('=') {
        return Ok(vec![(first.to_string(), words(value, var)?.join(" "))]);
    }
    words(rest, var)?.iter().map(|w| w.split_once('=').map(|(k, v)| (k.into(), v.into())).with_context(|| format!("{w}: want NAME=VALUE"))).collect()
}

/// `path` seen from `workdir`, without `.`, `..` and doubled slashes.
fn absolute(workdir: &str, path: &str) -> String {
    let full = if path.starts_with('/') { path.to_string() } else { format!("{workdir}/{path}") };
    let mut out: Vec<&str> = vec![];
    for part in full.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(out.pop()),
            p => out.push(p),
        }
    }
    format!("/{}", out.join("/"))
}

/// The name becomes a directory's, so it must not be one like `..`.
fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.ends_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-/:".contains(c))
}

fn short(label: &str) -> String {
    let one_line = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > 100 { format!("{}…", one_line.chars().take(99).collect::<String>()) } else { one_line }
}

/// `localhost/<dir>-<hash of its path>`, which no registry serves.
fn default_name(root: &Path) -> String {
    let name: String = root.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    format!("localhost/{}-{}", if name.is_empty() { "app" } else { &name }, &digest([root.to_string_lossy()])[..8])
}

/// Keeps a directory's two newest unnamed images, and any in use.
fn remove_old(prefix: &str) {
    let start = format!("{}_", prefix.replace('/', "_")); // as `image::dir` starts the name
    let mut found: Vec<(SystemTime, String)> = fs::read_dir(data_dir().join("images"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let id = e.file_name().to_string_lossy().into_owned();
            Some((e.path().join("config.json").metadata().ok()?.modified().ok()?, id)).filter(|(_, id)| id.starts_with(&start) && !id.contains(".tmp"))
        })
        .collect();
    found.sort();
    for (_, id) in found.iter().rev().skip(2) {
        let _ = list::remove(id); // refuses one in use
    }
}

/// The build cache's size limit: 5 GB, or FORGE_BUILD_CACHE_GB.
fn limit() -> u64 {
    let gb = std::env::var("FORGE_BUILD_CACHE_GB").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(5.0);
    (gb * 1e9) as u64
}

/// Deletes the least recently used layers and compiler caches until they take at most `limit` bytes; all of
/// them without one. Does nothing while a build runs. Built images keep their files.
pub fn clean(limit: Option<u64>) -> Result<Option<u64>> {
    let dir = layers_dir();
    if !dir.exists() {
        return Ok(Some(0));
    }
    let lock = File::create(dir.join("lock"))?;
    if lock.try_lock().is_err() {
        return Ok(None);
    }
    let mut found: Vec<(SystemTime, u64, PathBuf)> = vec![];
    for (parent, caches) in [(dir.clone(), false), (dir.join("caches"), true)] {
        for e in fs::read_dir(&parent)? {
            let e = e?;
            let path = e.path();
            if path.extension().is_some_and(|x| x == "run") && !path.exists() {
                fs::remove_file(&path)?; // its layer went in an earlier cleanup
            }
            if !e.file_type()?.is_dir() || !caches && matches!(e.file_name().to_str(), Some("empty" | "caches")) {
                continue;
            }
            // Without an id it is what a killed build left: oldest of all.
            let used = path.join("id").metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            let size = fs::read_to_string(path.join("size")).ok().and_then(|s| s.parse().ok());
            found.push((used, size.unwrap_or_else(|| list::disk_usage(&path)), path));
        }
    }
    found.sort();
    let mut total: u64 = found.iter().map(|f| f.1).sum();
    let mut freed = 0;
    let mut gone = vec![];
    let mut over = false;
    for (used, size, path) in found {
        let garbage = used == SystemTime::UNIX_EPOCH;
        if garbage || limit.is_none_or(|l| total > l) {
            over |= !garbage;
            total -= size;
            freed += size;
            gone.push(path);
        }
    }
    if !gone.is_empty() {
        list::remove_trees(&gone)?;
        if over && limit.is_some() {
            eprintln!("forge: build cache over its limit (FORGE_BUILD_CACHE_GB, default 5): removed {} MB, oldest first", freed / 1_000_000);
        }
    }
    Ok(Some(freed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_paths_and_reads_pairs() {
        assert_eq!(absolute("/a/b", "../c/./d//"), "/a/c/d");
        assert_eq!(absolute("/a", "/x/../../y"), "/y");
        assert_eq!(absolute("/", "."), "/");
        let var = |k: &str| (k == "V").then(|| "1 2".to_string());
        assert_eq!(pairs("A=$V B='x y'", &var).unwrap(), [("A".into(), "1 2".into()), ("B".into(), "x y".into())]);
        assert_eq!(pairs("A b  c", &var).unwrap(), [("A".into(), "b c".into())]);
        assert!(pairs("A=1 B", &var).is_err());
        assert_eq!(command("[\"a\", \"b\"]"), ["a", "b"]);
        assert_eq!(command("[ -f x ] && y"), ["/bin/sh", "-c", "[ -f x ] && y"]);
    }

    #[test]
    fn checks_image_names() {
        assert!(["a", "my-app", "ghcr.io/me/app:v1.2", "localhost:5000/x"].into_iter().all(valid_name));
        assert!(!["", "..", "../x", "-t", "a b", "a@sha256:1", "a/"].into_iter().any(valid_name));
    }

    #[test]
    fn cache_mounts() {
        let m = CacheMount::parse("type=cache,target=target,sharing=locked", "/src", "p1").unwrap();
        assert_eq!((m.id.as_str(), m.target.as_str(), m.locked), ("p1 /src/target", "/src/target", true));
        let m = CacheMount::parse("type=cache,target=/x,id=p1 /src/target", "/src", "p2").unwrap();
        assert_eq!(m.id, "id=p1 /src/target", "no name is another project's own cache");
        assert!(CacheMount::parse("type=bind,target=/x", "/", "p").is_err());
        assert!(CacheMount::parse("type=cache", "/", "p").is_err());
        assert!(CacheMount::parse("type=cache,target=/x,uid=1000", "/", "p").is_err());

        let env = [("GOPATH".to_string(), "/go".to_string())];
        let targets = |user| default_caches(&env, user, "p").0.into_iter().map(|m| m.target).collect::<Vec<_>>();
        assert_eq!(targets("root:root"), [CACHE_MOUNT, "/go/pkg/mod/cache/download"]);
        assert_eq!(targets("app"), [CACHE_MOUNT]);
    }
}
