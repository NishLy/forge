//! End-to-end `forge build`: a second build of an unchanged project is all cache hits.
#![cfg(unix)]
use std::fs;
use std::path::Path;
use std::process::Command;

fn build(proj: &Path, data: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_forge"))
        .args(["build", "-j", "2"])
        .arg(proj)
        .env("XDG_DATA_HOME", data)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
    stdout
}

#[test]
fn second_build_is_all_cache_hits() {
    let tmp = std::env::temp_dir().join(format!("forge-e2e-build-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let (proj, data) = (tmp.join("proj"), tmp.join("data"));
    fs::create_dir_all(proj.join("src")).unwrap();
    // A Rust crate (picked up by the Cargo adapter) plus a forge.build.toml step that uses its binary.
    fs::write(proj.join("Cargo.toml"), "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2024\"\n").unwrap();
    fs::write(proj.join("src/main.rs"), "fn main() { println!(\"hello from cargo\"); }\n").unwrap();
    assert!(Command::new("cargo").arg("generate-lockfile").current_dir(&proj).status().unwrap().success());
    fs::write(
        proj.join("forge.build.toml"),
        "[build.greet]\ncmd = \"./target/release/hello > greeting.txt\"\noutputs = [\"greeting.txt\"]\ndeps = [\"cargo\"]\n",
    )
    .unwrap();

    let first = build(&proj, &data);
    assert!(first.contains("2 steps: 2 built, 0 cached"), "{first}");
    assert_eq!(fs::read_to_string(proj.join("greeting.txt")).unwrap(), "hello from cargo\n");

    let second = build(&proj, &data);
    assert!(second.contains("2 steps: 0 built, 2 cached"), "{second}");

    // Outputs come back from the cache without running cargo.
    fs::remove_dir_all(proj.join("target")).unwrap();
    fs::remove_file(proj.join("greeting.txt")).unwrap();
    let third = build(&proj, &data);
    assert!(third.contains("2 steps: 0 built, 2 cached"), "{third}");
    assert!(proj.join("target/release/hello").is_file());
    assert_eq!(fs::read_to_string(proj.join("greeting.txt")).unwrap(), "hello from cargo\n");
    assert!(data.join("forge/cache/ac").read_dir().unwrap().count() >= 2);

    // Editing the source rebuilds cargo and its dependent.
    fs::write(proj.join("src/main.rs"), "fn main() { println!(\"hi again\"); }\n").unwrap();
    let fourth = build(&proj, &data);
    assert!(fourth.contains("2 steps: 2 built, 0 cached"), "{fourth}");
    assert_eq!(fs::read_to_string(proj.join("greeting.txt")).unwrap(), "hi again\n");
    let _ = fs::remove_dir_all(&tmp);
}

/// Needs a rootfs with busybox, e.g. alpine's: FORGE_TEST_ROOTFS=/path/to/alpine. Skipped when unset.
#[cfg(target_os = "linux")]
#[test]
fn services_run_on_a_copy_of_the_build_output() {
    let Ok(alpine) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let tmp = std::env::temp_dir().join(format!("forge-build-up-{}", std::process::id()));
    let proj = tmp.join(format!("buildup{}", std::process::id()));
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("v"), "one").unwrap();
    let cmd = format!("rm -rf rootfs; mkdir -p rootfs/bin rootfs/lib; cp {alpine}/lib/ld-musl* rootfs/lib; for c in sh cat sleep; do cp {alpine}/bin/busybox rootfs/bin/$c; done; cp v rootfs/v");
    fs::write(proj.join("forge.build.toml"), format!("[build.root]\ncmd = '{cmd}'\ninputs = ['v']\noutputs = ['rootfs']\n")).unwrap();
    fs::write(proj.join("forge.toml"), "[services.web]\nbuild = '.'\nreplicas = 2\ncmd = ['sh', '-c', 'echo x >> /written; exec sleep 1000']\n").unwrap();
    let forge = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_forge"));
        c.args(args).current_dir(&proj).env("XDG_DATA_HOME", tmp.join("data"));
        c
    };
    let read = |replica: &str, file: &str| String::from_utf8(forge(&["exec", "-f", "forge.toml", replica, "--", "cat", file]).output().unwrap().stdout).unwrap();

    let mut up = forge(&["up"]).spawn().unwrap();
    let written = || ["web-1", "web-2"].map(|r| read(r, "/written"));
    for _ in 0..100 {
        if written().iter().all(|w| !w.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let got = written();
    fs::write(proj.join("v"), "two").unwrap();
    let rebuilt = forge(&["build", "."]).status().unwrap().success();
    let (old, output) = (read("web-1", "/v"), fs::read_to_string(proj.join("rootfs/v")).unwrap());
    let in_output = proj.join("rootfs/written").exists();
    assert!(Command::new("kill").args(["-INT", &up.id().to_string()]).status().unwrap().success());
    up.wait().unwrap();
    let scratch = fs::read_dir(tmp.join("data/forge/containers")).map_or(0, |d| d.count());
    // A directory that is named is still the container's own root.
    assert!(forge(&["run", "./rootfs", "--", "sh", "-c", "echo x > /written"]).status().unwrap().success());
    let named = proj.join("rootfs/written").exists();
    assert!(forge(&["unshare", "--", "rm", "-rf", tmp.to_str().unwrap()]).status().unwrap().success());

    assert_eq!(got, ["x\n", "x\n"], "replicas share no files");
    assert!(!in_output && named);
    assert!(rebuilt && output == "two");
    assert_eq!(old, "one", "a build changed the files of a running replica");
    assert_eq!(scratch, 0);
}
