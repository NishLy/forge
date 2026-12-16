//! `forge build`: an incremental, content-addressed build of a step DAG.
//!
//! Steps come from language adapters (Cargo.toml, package.json, pyproject.toml/requirements.txt, go.mod)
//! and are overridden or extended per step by `forge.build.toml`:
//!
//! ```toml
//! [build.gen]
//! cmd = "./gen.sh > gen/out.txt"
//! inputs = ["gen.sh", "templates/**/*.tmpl"]
//! outputs = ["gen/out.txt"]
//! [build.app]
//! cmd = "make app"
//! inputs = ["src/**/*.c", "Makefile"]
//! outputs = ["app"]
//! deps = ["gen"]
//! env = { CC = "cc" }
//! ```
//!
//! A directory with a `Dockerfile` and no `forge.build.toml` is built from that instead, into a local image
//! (`dockerfile` reads it, `layers` caches its steps, `step` runs one). Linux only.

mod adapters;
mod cache;
mod dag;
#[cfg(target_os = "linux")]
mod dockerfile;
#[cfg(target_os = "linux")]
mod layers;
#[cfg(target_os = "linux")]
pub mod step;
mod remote;
mod server;

#[cfg(target_os = "linux")]
pub use remote::TOKEN_URL;
pub use server::serve;

use anyhow::{Context, Result, bail};
use cache::Cache;
use remote::Remote;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Run with `sh -c` (`cmd /C` on Windows) in the project dir.
    pub cmd: String,
    /// Files, directories, or globs (`*`, `?`, `**`) relative to the project dir.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Files or directories the step produces; these are cached and restored.
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Globs for what the step's tools write besides the outputs: never an input of any step.
    #[serde(skip)]
    pub scratch: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildFile {
    #[serde(default)]
    build: BTreeMap<String, Step>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Cached,
    Remote,
    /// Run on the remote worker, outputs downloaded like a remote cache hit.
    Exec,
    Built,
}

pub struct Opts {
    pub jobs: usize,
    pub remote: Option<String>,
    /// Run uncached steps on the `remote` server's worker (`forge cache serve --exec`).
    pub exec: bool,
    pub cache_dir: PathBuf,
}

/// Adapter steps, with same-named steps from `forge.build.toml` replacing them.
pub fn load(root: &Path) -> Result<BTreeMap<String, Step>> {
    let mut steps = adapters::detect(root)?;
    let file = root.join("forge.build.toml");
    if file.is_file() {
        let text = std::fs::read_to_string(&file)?;
        let parsed: BuildFile = toml::from_str(&text).with_context(|| format!("in {}", file.display()))?;
        steps.extend(parsed.build);
    }
    if steps.is_empty() {
        bail!("{}: no build steps (add a Dockerfile, forge.build.toml, or a Cargo.toml/package.json/pyproject.toml/requirements.txt/go.mod)", root.display());
    }
    Ok(steps)
}

fn cache_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    return crate::image::data_dir().join("cache");
    #[cfg(not(target_os = "linux"))]
    return std::env::var_os("XDG_DATA_HOME")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("forge")
        .join("cache");
}

/// Is `root` built from its Dockerfile? `forge.build.toml` goes first, detected languages after.
pub fn uses_dockerfile(root: &Path) -> bool {
    !root.join("forge.build.toml").is_file() && root.join("Dockerfile").is_file()
}

/// The options of `forge build` that are for a Dockerfile.
#[derive(Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct DockerArgs {
    /// Name of the image; by default one derived from the directory and the content.
    pub tag: Option<String>,
    /// Stage to build, by name or number, instead of the last.
    pub target: Option<String>,
    /// Run every step again, with empty compiler caches.
    pub no_cache: bool,
    /// `NAME=VALUE` for the file's `ARG`s.
    pub args: Vec<String>,
}

/// The `forge build` command. `docker` is for a Dockerfile, the others for steps.
/// `remote_exec` is also the remote cache, since the worker stores its results there.
pub fn run(dir: &Path, jobs: Option<usize>, remote_cache: Option<String>, remote_exec: Option<String>, docker: DockerArgs) -> Result<()> {
    let root = std::fs::canonicalize(dir).with_context(|| format!("build dir {}", dir.display()))?;
    if uses_dockerfile(&root) {
        if jobs.is_some() || remote_cache.is_some() || remote_exec.is_some() {
            bail!("--jobs, --remote-cache and --remote-exec don't work with a Dockerfile");
        }
        #[cfg(target_os = "linux")]
        return layers::build(&root, &docker).map(|(image, _)| println!("image {image}"));
        #[cfg(not(target_os = "linux"))]
        bail!("building a Dockerfile is Linux only for now");
    }
    if docker.tag.is_some() || docker.target.is_some() || docker.no_cache || !docker.args.is_empty() {
        bail!("--tag, --target, --no-cache and --build-arg are for a Dockerfile, which {} is not built from", root.display());
    }
    let steps = load(&root)?;
    let jobs = jobs.unwrap_or_else(|| thread::available_parallelism().map_or(1, |n| n.get()));
    let exec = remote_exec.is_some();
    let remote = remote_exec.or(remote_cache);
    let done = build(&root, &steps, &Opts { jobs, remote, exec, cache_dir: cache_dir() })?;
    let count = |k| done.values().filter(|o| **o == k).count();
    let (built, execd) = (count(Outcome::Built), count(Outcome::Exec));
    let execd_text = if exec { format!(", {execd} remote-exec") } else { String::new() };
    println!("{} steps: {built} built{execd_text}, {} cached", done.len(), done.len() - built - execd);
    Ok(())
}

/// Build a `forge.toml` service's `build` dir: what `forge run` takes as its target, and a digest.
/// That is the image its Dockerfile makes, or one made from the `rootfs` dir its steps must produce. The digest changes whenever any step's cache key does, so callers can tell a new build from the last one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // callers (dev, up) are Linux-only
pub fn service(dir: &Path) -> Result<(String, String)> {
    use sha2::{Digest, Sha256};
    let root = std::fs::canonicalize(dir).with_context(|| format!("build dir {}", dir.display()))?;
    #[cfg(target_os = "linux")]
    if uses_dockerfile(&root) {
        return layers::build(&root, &DockerArgs::default());
    }
    let steps = load(&root)?;
    let jobs = thread::available_parallelism().map_or(1, |n| n.get());
    let (_, keys) = build_keyed(&root, &steps, &Opts { jobs, remote: None, exec: false, cache_dir: cache_dir() })?;
    let rootfs = root.join("rootfs");
    if !rootfs.is_dir() {
        bail!("{}: the build must produce a `rootfs` directory", root.display());
    }
    // A copy, so that containers don't write into the build output, and the next build not into theirs.
    #[cfg(target_os = "linux")]
    let target = layers::from_rootfs(&root)?;
    #[cfg(not(target_os = "linux"))]
    let target = rootfs.display().to_string();
    let mut h = Sha256::new();
    for (name, key) in &keys {
        h.update(format!("{name}={key}\n"));
    }
    Ok((target, h.finalize().iter().map(|b| format!("{b:02x}")).collect()))
}

/// `forge cache prune`: the build cache, all of it.
#[cfg(target_os = "linux")]
pub fn prune() -> Result<()> {
    let Some(layers) = layers::clean(None)? else { bail!("a build is running; try again when it is done") };
    let steps = cache_dir();
    let mut freed = layers;
    if steps.exists() {
        freed += crate::image::list::disk_usage(&steps);
        std::fs::remove_dir_all(&steps)?;
    }
    println!("removed {:.1} MB of build cache (built images keep the files they use)", freed as f64 / 1e6);
    Ok(())
}

/// Run every step whose key is not cached, up to `jobs` at once; stop launching on the first failure.
pub fn build(root: &Path, steps: &BTreeMap<String, Step>, opts: &Opts) -> Result<BTreeMap<String, Outcome>> {
    build_keyed(root, steps, opts).map(|(done, _)| done)
}

/// `build`, also returning each step's cache key.
fn build_keyed(root: &Path, steps: &BTreeMap<String, Step>, opts: &Opts) -> Result<(BTreeMap<String, Outcome>, BTreeMap<String, String>)> {
    dag::check(steps)?;
    let cache = Cache::open(&opts.cache_dir, root)?;
    let remote = opts.remote.as_deref().map(Remote::new);
    // Input globs never match outputs, so a step's results can't feed back into its own key.
    let outputs = steps.values().flat_map(|s| &s.outputs).filter_map(|o| cache::safe_rel(o).ok());
    let skip: Vec<String> = outputs
        .map(|o| o.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/"))
        .chain(steps.values().flat_map(|s| s.scratch.clone()))
        .collect();
    let mut waiting: HashMap<&str, usize> = steps.iter().map(|(n, s)| (n.as_str(), s.deps.len())).collect();
    let mut ready: Vec<&str> = steps.iter().rev().filter(|(_, s)| s.deps.is_empty()).map(|(n, _)| n.as_str()).collect();
    let mut keys: HashMap<&str, String> = HashMap::new();
    let mut done = BTreeMap::new();
    let mut failed: Option<anyhow::Error> = None;
    let (tx, rx) = mpsc::channel();
    thread::scope(|sc| {
        let mut running = 0;
        loop {
            while failed.is_none() && running < opts.jobs.max(1) {
                let Some(name) = ready.pop() else { break };
                let step = &steps[name];
                let dep_keys: Vec<String> = step.deps.iter().map(|d| keys[d.as_str()].clone()).collect();
                // A remote step needs every upstream output in its input tree, not just its direct deps'.
                let mut upstream: Vec<&str> = Vec::new();
                let mut stack: Vec<&str> = if opts.exec { step.deps.iter().map(|d| d.as_str()).collect() } else { vec![] };
                while let Some(d) = stack.pop() {
                    if !upstream.contains(&d) {
                        upstream.push(d);
                        stack.extend(steps[d].deps.iter().map(|d| d.as_str()));
                    }
                }
                let tree_keys: Vec<String> = upstream.iter().map(|d| keys[d].clone()).collect();
                let remote = remote.as_ref().map(|r| (r, opts.exec));
                let (tx, cache, skip) = (tx.clone(), &cache, &skip);
                running += 1;
                sc.spawn(move || {
                    let t = Instant::now();
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_step(root, step, &dep_keys, &tree_keys, cache, remote, skip)))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("panicked")));
                    let _ = tx.send((name, r, t.elapsed()));
                });
            }
            if running == 0 {
                break;
            }
            let (name, res, took) = rx.recv().expect("each worker sends once");
            running -= 1;
            match res {
                Ok((key, outcome)) => {
                    match outcome {
                        Outcome::Built => println!("  built {name} ({:.1}s)", took.as_secs_f64()),
                        Outcome::Cached => println!(" cached {name}"),
                        Outcome::Remote => println!(" remote {name}"),
                        Outcome::Exec => println!("   exec {name} ({:.1}s, remote worker)", took.as_secs_f64()),
                    }
                    keys.insert(name, key);
                    done.insert(name.to_string(), outcome);
                    for (n, s) in steps {
                        let hits = s.deps.iter().filter(|d| *d == name).count();
                        let w = waiting.get_mut(n.as_str()).unwrap();
                        if hits > 0 {
                            *w -= hits;
                            if *w == 0 {
                                ready.push(n);
                            }
                        }
                    }
                }
                Err(e) => drop(failed.get_or_insert(e.context(format!("step {name} failed")))),
            }
        }
    });
    cache.save_stats()?;
    match failed {
        Some(e) => Err(e),
        None => Ok((done, keys.into_iter().map(|(n, k)| (n.to_string(), k)).collect())),
    }
}

/// `remote` is the remote cache and whether to run uncached steps on its worker.
fn run_step(root: &Path, step: &Step, dep_keys: &[String], tree_keys: &[String], cache: &Cache, remote: Option<(&Remote, bool)>, skip: &[String]) -> Result<(String, Outcome)> {
    let (remote, remote_exec) = (remote.map(|r| r.0), remote.is_some_and(|r| r.1));
    let inputs = cache.inputs(&step.inputs, skip)?;
    let key = cache::key(step, &inputs, dep_keys);
    // An entry that can't be restored is no hit: running the step replaces it.
    let restored = |m: &String| cache.restore(m, &step.outputs).inspect_err(|e| eprintln!("warning: cache entry {key}: {e:#}; not used")).is_ok();
    if cache.lookup(&key).as_ref().is_some_and(restored) {
        return Ok((key, Outcome::Cached));
    }
    if remote.and_then(|r| cache.pull(r, &key)).as_ref().is_some_and(restored) {
        return Ok((key, Outcome::Remote));
    }
    if let Some(r) = remote.filter(|_| remote_exec) {
        let tree = cache.input_tree(&inputs, tree_keys)?;
        let action = serde_json::json!({ "key": key, "cmd": step.cmd, "env": step.env, "inputs": tree, "outputs": step.outputs });
        if cache.upload(r, &tree) && r.exec(action.to_string().as_bytes())? {
            let m = cache.pull(r, &key).context("the remote worker ran the step but its result is not in the remote cache")?;
            if restored(&m) {
                return Ok((key, Outcome::Exec));
            }
        }
    }
    exec(root, step)?;
    // A remote step ran on just the files in its key. This one may have read a later edit: then its result must not
    // be kept for the files we looked at, nor what follows from it, so it gets a key that no build asks for.
    // shortcut: an edit that is undone before the step ends isn't seen, compare times of change too if that bites.
    if cache.inputs(&step.inputs, skip).ok() != Some(inputs) {
        let key = cache::key(step, &[], &[key, format!("{:?} {}", std::time::SystemTime::now(), std::process::id())]);
        cache.store(&key, &step.outputs)?;
        return Ok((key, Outcome::Built));
    }
    let manifest = cache.store(&key, &step.outputs)?;
    if let Some(r) = remote {
        cache.push(r, &key, &manifest);
    }
    Ok((key, Outcome::Built))
}

// shortcut: steps run on the host with the caller's environment, and only `env` and the command are in the key (not PATH or tool versions); upgrade to running steps in a forge container for hermetic builds.
// shortcut: running steps are not killed when another fails, they finish first; upgrade by keeping Child handles and killing them.
fn exec(root: &Path, step: &Step) -> Result<()> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        // raw_arg: cmd.exe has its own quoting rules, so pass the line through untouched.
        std::os::windows::process::CommandExt::raw_arg(c.arg("/C"), &step.cmd);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(&step.cmd);
        c
    };
    let out = cmd.current_dir(root).envs(&step.env).stdin(Stdio::null()).output().with_context(|| format!("start `{}`", step.cmd))?;
    if !out.status.success() {
        let (o, e) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        bail!("`{}` exited with {}:\n{o}{e}", step.cmd, out.status);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use cache::tests::tmpdir;
    use std::fs;

    fn steps(toml_text: &str) -> BTreeMap<String, Step> {
        toml::from_str::<BuildFile>(toml_text).unwrap().build
    }

    fn opts(cache: &Path, jobs: usize, remote: Option<&str>) -> Opts {
        Opts { jobs, remote: remote.map(String::from), exec: false, cache_dir: cache.to_path_buf() }
    }

    fn outcomes(r: &BTreeMap<String, Outcome>) -> Vec<(&str, Outcome)> {
        r.iter().map(|(n, o)| (n.as_str(), *o)).collect()
    }

    const CHAIN: &str = r#"
        [build.a]
        cmd = "cat a.txt > out_a; echo a >> log"
        inputs = ["a.txt"]
        outputs = ["out_a"]
        [build.b]
        cmd = "mkdir -p out_b && cat out_a b.txt > out_b/f; echo b >> log"
        inputs = ["b.txt"]
        outputs = ["out_b"]
        deps = ["a"]
        [build.c]
        cmd = "echo c > out_c; echo c >> log"
        outputs = ["out_c"]
    "#;

    #[test]
    fn rebuilds_changed_steps_and_their_dependents_only() {
        use Outcome::*;
        let d = tmpdir("invalidate");
        let root = d.join("proj");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "A").unwrap();
        fs::write(root.join("b.txt"), "B").unwrap();
        let (s, o) = (steps(CHAIN), opts(&d.join("cache"), 4, None));
        let build = || outcomes(&build(&root, &s, &o).unwrap()).into_iter().map(|(n, o)| (n.to_string(), o)).collect::<Vec<_>>();
        let expect = |v: [(&str, Outcome); 3]| v.map(|(n, o)| (n.to_string(), o)).to_vec();

        assert_eq!(build(), expect([("a", Built), ("b", Built), ("c", Built)]));
        assert_eq!(build(), expect([("a", Cached), ("b", Cached), ("c", Cached)]));
        fs::write(root.join("b.txt"), "B2").unwrap();
        assert_eq!(build(), expect([("a", Cached), ("b", Built), ("c", Cached)]));
        fs::write(root.join("a.txt"), "A2").unwrap();
        assert_eq!(build(), expect([("a", Built), ("b", Built), ("c", Cached)]), "a change reaches downstream b");
        assert_eq!(fs::read_to_string(root.join("out_b/f")).unwrap(), "A2B2");

        // A cache hit restores deleted outputs without running the command.
        fs::remove_dir_all(root.join("out_b")).unwrap();
        fs::write(root.join("a.txt"), "A").unwrap();
        fs::write(root.join("b.txt"), "B").unwrap();
        assert_eq!(build(), expect([("a", Cached), ("b", Cached), ("c", Cached)]));
        assert_eq!(fs::read_to_string(root.join("out_b/f")).unwrap(), "AB");
        assert_eq!(fs::read_to_string(root.join("log")).unwrap().lines().count(), 6, "3 + 1 + 2 commands ran");
    }

    #[test]
    fn a_damaged_entry_is_built_again_and_replaced() {
        let d = tmpdir("damaged");
        let root = d.join("proj");
        fs::create_dir_all(&root).unwrap();
        let (s, o) = (steps("[build.a]\ncmd = \"mkdir -p out && echo a > out/f\"\noutputs = [\"out\"]\n"), opts(&d.join("cache"), 1, None));
        let run = || {
            let _ = fs::remove_dir_all(root.join("out"));
            let outcome = build(&root, &s, &o).unwrap()["a"];
            (outcome, fs::read_to_string(root.join("out/f")).unwrap())
        };
        let file = |sub: &str| fs::read_dir(d.join("cache").join(sub)).unwrap().next().unwrap().unwrap().path();
        assert_eq!(run(), (Outcome::Built, "a\n".into()));
        fs::write(file("cas"), "b\n").unwrap();
        assert_eq!(run(), (Outcome::Built, "a\n".into()));
        fs::remove_file(file("cas")).unwrap();
        assert_eq!(run(), (Outcome::Built, "a\n".into()));
        fs::write(file("ac"), "").unwrap();
        assert_eq!(run(), (Outcome::Built, "a\n".into()));
        assert_eq!(run(), (Outcome::Cached, "a\n".into()));
    }

    #[test]
    fn an_edit_during_a_step_is_not_cached_as_the_old_files() {
        use Outcome::*;
        let d = tmpdir("midway");
        let root = d.join("proj");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("in"), "old").unwrap();
        let o = opts(&d.join("cache"), 4, None);
        let run = |edit: &str| {
            let s = steps(&format!("[build.a]\ncmd = \"{edit}cat in > out_a\"\ninputs = [\"in\"]\noutputs = [\"out_a\"]\n[build.b]\ncmd = \"cat out_a > out_b\"\noutputs = [\"out_b\"]\ndeps = [\"a\"]\n"));
            let r = build(&root, &s, &o).unwrap();
            (r["a"], r["b"], fs::read_to_string(root.join("out_b")).unwrap())
        };
        // The step itself plays the user who saves `in` after it was hashed.
        let edit = "[ -e saved ] || echo -n new > in; touch saved; ";
        assert_eq!(run(edit), (Built, Built, "new".into()));
        fs::write(root.join("in"), "old").unwrap();
        assert_eq!(run(edit), (Built, Built, "old".into()), "not what was made of `new`");
        assert_eq!(run(edit), (Cached, Cached, "old".into()));
        fs::write(root.join("in"), "new").unwrap();
        assert_eq!(run(edit), (Built, Built, "new".into()));
    }

    /// Each of 3 steps waits until all 3 have started: passes only if they run concurrently.
    fn rendezvous(n: usize) -> String {
        (0..n)
            .map(|i| format!(
                "[build.p{i}]\ncmd = \"touch started_{i}; for t in 1 2 3 4 5 6 7 8 9 10; do [ $(ls started_* | wc -l) -ge {n} ] && echo ok > done_{i} && exit 0; sleep 0.1; done; echo waited alone; exit 1\"\noutputs = [\"done_{i}\"]\n"
            ))
            .collect::<String>()
            + &format!("[build.last]\ncmd = \"cat {} > all\"\noutputs = [\"all\"]\ndeps = [{}]\n",
                (0..n).map(|i| format!("done_{i}")).collect::<Vec<_>>().join(" "),
                (0..n).map(|i| format!("\"p{i}\"")).collect::<Vec<_>>().join(", "))
    }

    #[test]
    fn runs_ready_steps_in_parallel_and_fails_fast() {
        let d = tmpdir("parallel");
        let root = d.join("proj");
        fs::create_dir_all(&root).unwrap();
        let s = steps(&rendezvous(3));
        let r = build(&root, &s, &opts(&d.join("cache"), 3, None)).unwrap();
        assert!(r.values().all(|o| *o == Outcome::Built));
        assert_eq!(fs::read_to_string(root.join("all")).unwrap(), "ok\nok\nok\n", "last ran after all its deps");

        // One job at a time: p0 waits alone, fails, and nothing else starts.
        let root = d.join("proj1");
        fs::create_dir_all(&root).unwrap();
        let err = format!("{:#}", build(&root, &s, &opts(&d.join("cache1"), 1, None)).unwrap_err());
        assert!(err.contains("step p0 failed") && err.contains("waited alone"), "{err}");
        assert!(!root.join("started_1").exists() && !root.join("started_2").exists());
    }

    #[test]
    fn diamond_dependencies_run_once() {
        let d = tmpdir("diamond");
        let root = d.join("proj");
        fs::create_dir_all(&root).unwrap();
        let s = steps(
            "[build.a]\ncmd='echo a >> log'\n[build.b]\ncmd='echo b >> log'\ndeps=['a']\n[build.c]\ncmd='echo c >> log'\ndeps=['a']\n[build.d]\ncmd='echo d >> log'\ndeps=['b','c']\n",
        );
        build(&root, &s, &opts(&d.join("cache"), 4, None)).unwrap();
        let log = fs::read_to_string(root.join("log")).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!((lines.len(), lines[0], lines[3]), (4, "a", "d"));
    }

    /// A tiny bazel-remote stand-in: GET/PUT of whole bodies keyed by path.
    #[cfg(target_os = "linux")]
    type Store = std::sync::Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>;

    #[cfg(target_os = "linux")]
    fn serve() -> (String, Store) {
        use std::io::{BufRead, BufReader, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/prefix", l.local_addr().unwrap());
        let store = Store::default();
        let s = store.clone();
        thread::spawn(move || {
            for conn in l.incoming() {
                let (conn, s) = (conn.unwrap(), s.clone());
                thread::spawn(move || {
                    let mut r = BufReader::new(conn.try_clone().unwrap());
                    let mut w = conn;
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = line.split_whitespace();
                        let (method, path) = (parts.next().unwrap().to_string(), parts.next().unwrap().to_string());
                        let mut len = 0;
                        loop {
                            let mut h = String::new();
                            r.read_line(&mut h).unwrap();
                            if h.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                len = v.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0; len];
                        r.read_exact(&mut body).unwrap();
                        let (status, body) = match method.as_str() {
                            "PUT" => {
                                s.lock().unwrap().insert(path, body);
                                (200, vec![])
                            }
                            _ => s.lock().unwrap().get(&path).map_or((404, vec![]), |b| (200, b.clone())),
                        };
                        write!(w, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
                        w.write_all(&body).unwrap();
                    }
                });
            }
        });
        (url, store)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remote_cache_round_trip_and_fallback() {
        use Outcome::*;
        let d = tmpdir("remote");
        let root = d.join("proj");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "A").unwrap();
        fs::write(root.join("b.txt"), "B").unwrap();
        let s = steps(CHAIN);
        let (url, store) = serve();

        let r = build(&root, &s, &opts(&d.join("cache1"), 4, Some(&url))).unwrap();
        assert!(r.values().all(|o| *o == Built));
        let keys: Vec<String> = store.lock().unwrap().keys().cloned().collect();
        assert_eq!(keys.iter().filter(|k| k.starts_with("/prefix/ac/")).count(), 3);
        assert!(keys.iter().any(|k| k.starts_with("/prefix/cas/")));

        // Fresh machine: empty local cache, no outputs. Everything comes from the remote.
        for o in ["out_a", "out_c", "log"] {
            fs::remove_file(root.join(o)).unwrap();
        }
        fs::remove_dir_all(root.join("out_b")).unwrap();
        let r = build(&root, &s, &opts(&d.join("cache2"), 4, Some(&url))).unwrap();
        assert_eq!(outcomes(&r), [("a", Remote), ("b", Remote), ("c", Remote)]);
        assert_eq!(fs::read_to_string(root.join("out_b/f")).unwrap(), "AB");
        assert!(!root.join("log").exists(), "no command ran");

        // A dead remote is a warning, not a failure.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let r = build(&root, &s, &opts(&d.join("cache3"), 4, Some(&format!("http://{dead}")))).unwrap();
        assert!(r.values().all(|o| *o == Built));
    }
}
