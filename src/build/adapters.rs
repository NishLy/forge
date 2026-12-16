//! Default build steps for common project types, detected from their manifest files.

use super::Step;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn step(cmd: &str, inputs: Vec<String>, outputs: &[&str], deps: &[&str]) -> Step {
    let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    // Version control, and what Python writes next to the sources.
    let scratch = strings(&["**/.git", "**/.hg", "**/.jj", "**/.svn", "**/.venv", "**/__pycache__", "**/*.egg-info"]);
    Step { cmd: cmd.into(), inputs, outputs: strings(outputs), deps: strings(deps), env: BTreeMap::new(), scratch }
}

/// The whole project, hidden directories too: a compiler can take in any file (`go:embed`, `include_str!`, package data).
/// An edit that doesn't matter costs a short incremental run; a missed one would give an old binary.
// shortcut: files outside the project dir (`../lib`, a parent workspace) aren't seen, add their paths when monorepos need it.
fn everything() -> Vec<String> {
    vec!["**".into(), "**/.*/**".into()]
}

/// The given files that exist, plus globs (kept even if they match nothing).
fn inputs(root: &Path, files: &[&str], globs: &[&str]) -> Vec<String> {
    let files = files.iter().filter(|f| root.join(f).is_file());
    files.chain(globs).map(|s| s.to_string()).collect()
}

pub fn detect(root: &Path) -> Result<BTreeMap<String, Step>> {
    let mut steps = BTreeMap::new();
    if root.join("Cargo.toml").is_file() {
        steps.insert("cargo".into(), rust(root)?);
    }
    if root.join("package.json").is_file() {
        node(root, &mut steps)?;
    }
    python(root, &mut steps)?;
    if root.join("go.mod").is_file() {
        steps.insert("go".into(), step("go build -o bin/ ./...", everything(), &["bin"], &[]));
    }
    Ok(steps)
}

// shortcut: only the package's default binary (src/main.rs) is an output, upgrade to `cargo metadata` targets for [[bin]]s and workspaces.
fn rust(root: &Path) -> Result<Step> {
    let manifest: toml::Table = toml::from_str(&fs::read_to_string(root.join("Cargo.toml"))?).context("Cargo.toml")?;
    let name = manifest.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str());
    let bin = name.filter(|_| root.join("src/main.rs").is_file()).map(|n| format!("target/release/{n}{}", std::env::consts::EXE_SUFFIX));
    let outs: Vec<&str> = bin.iter().map(|b| b.as_str()).collect();
    let mut s = step("cargo build --release", everything(), &outs, &[]);
    // The declared output is under ./target; a CARGO_TARGET_DIR from the user's shell would move it.
    s.env.insert("CARGO_TARGET_DIR".into(), "target".into());
    s.scratch.push("target".into());
    Ok(s)
}

fn node(root: &Path, steps: &mut BTreeMap<String, Step>) -> Result<()> {
    let pkg: serde_json::Value = serde_json::from_str(&fs::read_to_string(root.join("package.json"))?).context("package.json")?;
    let locked = root.join("package-lock.json").is_file();
    let ins = inputs(root, &["package.json", "package-lock.json"], &[]);
    // npm skips node_modules when there are no dependencies, but it is the step's declared output.
    let cmd = format!("{} && node -e \"require('fs').mkdirSync('node_modules',{{recursive:true}})\"", if locked { "npm ci" } else { "npm install" });
    steps.insert("npm-install".into(), step(&cmd, ins, &["node_modules"], &[]));
    if pkg["scripts"]["build"].is_string() {
        // Whole project: build configs live at the root (vite.config.ts, build.js); node_modules/dist are outputs, so skipped.
        let ins = inputs(root, &[], &["**"]);
        steps.insert("npm-build".into(), step("npm run build", ins, &["dist"], &["npm-install"]));
    }
    Ok(())
}

/// Does this line of a requirements.txt lead to another file, such as `-r base.txt`, `-e .` or `libs/x.whl`?
fn names_files(line: &str) -> bool {
    let line = line.split('#').next().unwrap_or("").trim();
    let options = ["-r", "-c", "-e", "-f", "--requirement", "--constraint", "--editable", "--find-links", ".", "file:"];
    options.iter().any(|o| line.starts_with(o)) || line.contains("@ file:") || (line.contains('/') && !line.contains("://"))
}

fn python(root: &Path, steps: &mut BTreeMap<String, Step>) -> Result<()> {
    let py = if cfg!(windows) { "python" } else { "python3" };
    if root.join("requirements.txt").is_file() {
        let cmd = format!("{py} -m pip install --upgrade -r requirements.txt --target .forge/pydeps");
        // Alone it decides what is installed, unless it names other files. Then any file may matter.
        let text = fs::read_to_string(root.join("requirements.txt"))?;
        let ins = if text.lines().any(names_files) { everything() } else { vec!["requirements.txt".into()] };
        steps.insert("pip-deps".into(), step(&cmd, ins, &[".forge/pydeps"], &[]));
    }
    if root.join("pyproject.toml").is_file() {
        // setuptools leaves build/ and *.egg-info in the tree; their .py copies would change the next build's inputs.
        // shortcut: a non-hidden virtualenv dir (e.g. `venv/`) is hashed as input; name it `.venv` or override the step's inputs.
        let clean = "import glob,os,shutil; [shutil.rmtree(p) for p in ['build', *glob.glob('*.egg-info')] if os.path.isdir(p)]";
        let cmd = format!("{py} -m pip wheel --no-deps -w dist . && {py} -c \"{clean}\"");
        steps.insert("py-wheel".into(), step(&cmd, everything(), &["dist"], &[]));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::cache::tests::tmpdir;

    #[test]
    fn detects_each_language() {
        let d = tmpdir("adapters");
        fs::write(d.join("Cargo.toml"), "[package]\nname = \"app\"").unwrap();
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(d.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(d.join("package.json"), r#"{"scripts": {"build": "tsc"}}"#).unwrap();
        fs::write(d.join("requirements.txt"), "").unwrap();
        fs::write(d.join("go.mod"), "module x").unwrap();
        let s = detect(&d).unwrap();
        assert_eq!(s.keys().collect::<Vec<_>>(), ["cargo", "go", "npm-build", "npm-install", "pip-deps"]);
        assert_eq!(s["cargo"].outputs, [format!("target/release/app{}", std::env::consts::EXE_SUFFIX)]);
        for n in ["cargo", "go"] {
            assert_eq!(s[n].inputs, everything(), "{n}");
        }
        assert_eq!(s["pip-deps"].inputs, ["requirements.txt"]);
        let lines = ["-r base.txt", "-e .", "./lib", "libs/x.whl", "x @ file:///y"];
        assert!(lines.iter().all(|l| names_files(l)));
        let lines = ["flask==3 # via a/b", "x @ https://h/x.whl", "--index-url https://h/i", "    --hash=sha256:ab"];
        assert!(!lines.iter().any(|l| names_files(l)));
        assert!(s["npm-install"].cmd.starts_with("npm install && "), "{}", s["npm-install"].cmd);
        assert_eq!(s["npm-build"].inputs, ["**"]);
        assert_eq!(s["npm-build"].deps, ["npm-install"]);
        crate::build::dag::check(&s).unwrap();
    }
}
