//! Builds a Dockerfile from a local base image, without the internet.
//! Needs a rootfs with a shell, e.g. alpine's: FORGE_TEST_ROOTFS=/path/to/alpine cargo test. Skipped when unset.
#![cfg(target_os = "linux")]
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

fn forge(data: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_forge")).args(args).env("XDG_DATA_HOME", data).output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned())
}

#[test]
fn reuses_layers_and_skips_unneeded_stages() {
    let Ok(rootfs) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let tmp = std::env::temp_dir().join(format!("forge-dockerfile-{}", std::process::id()));
    let (proj, data) = (tmp.join("proj"), tmp.join("data"));
    let base = data.join("forge/images/base");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(proj.join("src")).unwrap();
    assert!(Command::new("cp").args(["-a", &rootfs]).arg(base.join("rootfs")).status().unwrap().success());
    fs::write(base.join("config.json"), r#"{"config": {"Cmd": ["base-cmd"]}}"#).unwrap();
    fs::write(proj.join(".dockerignore"), "**/*.log\n").unwrap();
    fs::write(proj.join("src/in"), "one").unwrap();
    fs::write(
        proj.join("Dockerfile"),
        "FROM base AS build\nRUN echo tool > /tool\nCOPY src /src\n\
         RUN --mount=type=cache,target=/keep cat /tool /src/in > /out; cat /keep/last >> /out; cp /src/in /keep/last; rm /tool\n\
         FROM base AS broken\nRUN exit 1\n\
         FROM base\nCOPY --from=build /out /out\nENTRYPOINT [\"cat\"]\nCMD [\"/out\"]\n",
    )
    .unwrap();
    let build = |extra: &[&str]| forge(&data, &[&["build", "-t", "app", proj.to_str().unwrap()], extra].concat());

    let (ok, out) = build(&[]);
    assert!(ok && out.contains("4 steps: 4 built, 0 cached"), "{out}");
    assert_eq!(forge(&data, &["run", "app"]), (true, "tool\none".into()));

    fs::write(proj.join("src/x.log"), "ignored").unwrap();
    let (_, out) = build(&[]);
    assert!(out.contains("4 steps: 0 built, 4 cached"), "{out}");

    // Only what follows the changed COPY runs again, and it finds what the last run left in the cache mount.
    fs::write(proj.join("src/in"), "two").unwrap();
    let (_, out) = build(&[]);
    assert!(out.contains("4 steps: 3 built, 1 cached"), "{out}");
    assert_eq!(forge(&data, &["run", "app"]).1, "tool\ntwoone");

    let (_, out) = build(&["--no-cache"]);
    assert!(out.contains("4 steps: 4 built, 0 cached"), "{out}");
    assert!(forge(&data, &["run", "app"]).1.starts_with("tool\ntwo") && !forge(&data, &["run", "app"]).1.contains("twotwo"));

    // A stage by name or number, without the ones after it.
    for t in ["BUILD", "0"] {
        let (ok, out) = forge(&data, &["build", "-t", "tool", "--target", t, proj.to_str().unwrap()]);
        assert!(ok && out.contains("3 steps: 0 built, 3 cached"), "{out}");
    }
    assert_eq!(forge(&data, &["run", "tool", "--", "cat", "/src/in"]).1, "two");
    let (ok, out) = build(&["--target", "nope"]);
    assert!(!ok && out.contains("named: build, broken"), "{out}");

    let (ok, out) = forge(&data, &["cache", "prune"]);
    assert!(ok, "{out}");
    assert!(forge(&data, &["run", "app"]).0, "the image outlives the cache");

    fs::write(proj.join("Dockerfile"), "FROM base\nRUN exit 3\n").unwrap();
    let (ok, out) = build(&[]);
    assert!(!ok && out.contains("line 2") && out.contains("exit status: 3"), "{out}");
    assert!(forge(&data, &["unshare", "--", "rm", "-rf", tmp.to_str().unwrap()]).0);
}

#[test]
fn builds_at_once_keep_each_others_layers() {
    let Ok(rootfs) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let tmp = std::env::temp_dir().join(format!("forge-two-builds-{}", std::process::id()));
    let (proj, data) = (tmp.join("proj"), tmp.join("data"));
    let base = data.join("forge/images/base");
    fs::create_dir_all(&base).unwrap();
    fs::create_dir_all(&proj).unwrap();
    assert!(Command::new("cp").args(["-a", &rootfs]).arg(base.join("rootfs")).status().unwrap().success());
    fs::write(base.join("config.json"), "{}").unwrap();
    fs::write(proj.join("in"), "in").unwrap();
    fs::write(proj.join("Dockerfile"), "FROM base AS one\nCOPY in /in\nRUN echo made > /made\nFROM one\nRUN sleep 4; cat /in /made\n").unwrap();
    let proj = proj.to_str().unwrap();

    let mut slow = Command::new(env!("CARGO_BIN_EXE_forge")).args(["build", "-t", "slow", proj]).env("XDG_DATA_HOME", &data).stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(slow.stdout.take().unwrap()).lines().map(Result::unwrap);
    assert!(lines.any(|l| l.contains("run RUN sleep")));
    let (ok, out) = forge(&data, &["build", "--no-cache", "--target", "one", "-t", "one", proj]);
    assert!(ok && slow.try_wait().unwrap().is_none(), "ends while the other still runs: {out}");
    let rest: Vec<_> = lines.collect();
    assert!(slow.wait().unwrap().success(), "{rest:?}");
    assert_eq!(forge(&data, &["run", "slow", "--", "cat", "/in", "/made"]), (true, "inmade\n".into()));
    assert!(forge(&data, &["unshare", "--", "rm", "-rf", tmp.to_str().unwrap()]).0);
}

#[test]
fn projects_share_only_caches_they_name() {
    let Ok(rootfs) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let tmp = std::env::temp_dir().join(format!("forge-caches-{}", std::process::id()));
    let data = tmp.join("data");
    let base = data.join("forge/images/base");
    fs::create_dir_all(&base).unwrap();
    assert!(Command::new("cp").args(["-a", &rootfs]).arg(base.join("rootfs")).status().unwrap().success());
    fs::write(base.join("config.json"), "{}").unwrap();
    // The steps of `take` are the same in both projects: no layer may come from the one with other caches.
    let take = "FROM base\nRUN cat $PIP_CACHE_DIR/f > /got; true\nRUN --mount=type=cache,target=/own --mount=type=cache,id=ours,target=/named cat /own/f /named/f >> /got; true\n";
    let build = |name: &str, file: &str| {
        let proj = tmp.join(name);
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("Dockerfile"), file).unwrap();
        let (ok, out) = forge(&data, &["build", "-t", name, proj.to_str().unwrap()]);
        assert!(ok, "{out}");
        forge(&data, &["run", name, "--", "cat", "/got"]).1
    };
    // Filled in one stage and one build, found in another.
    build("first", "FROM base\nRUN --mount=type=cache,target=/own --mount=type=cache,id=ours,target=/named mkdir -p $PIP_CACHE_DIR; echo own > /own/f; echo pip > $PIP_CACHE_DIR/f; echo named > /named/f; touch /got\n");
    assert_eq!(build("first", take), "pip\nown\nnamed\n");
    assert_eq!(build("second", take), "named\n");
    assert!(forge(&data, &["unshare", "--", "rm", "-rf", tmp.to_str().unwrap()]).0);
}
