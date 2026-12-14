//! End-to-end `fastcon build`: a second build of an unchanged project is all cache hits.
#![cfg(unix)]
use std::fs;
use std::path::Path;
use std::process::Command;

fn build(proj: &Path, data: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_fastcon"))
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
    let tmp = std::env::temp_dir().join(format!("fastcon-e2e-build-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let (proj, data) = (tmp.join("proj"), tmp.join("data"));
    fs::create_dir_all(proj.join("src")).unwrap();
    // A Rust crate (picked up by the Cargo adapter) plus a fastcon.build.toml step that uses its binary.
    fs::write(proj.join("Cargo.toml"), "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2024\"\n").unwrap();
    fs::write(proj.join("src/main.rs"), "fn main() { println!(\"hello from cargo\"); }\n").unwrap();
    assert!(Command::new("cargo").arg("generate-lockfile").current_dir(&proj).status().unwrap().success());
    fs::write(
        proj.join("fastcon.build.toml"),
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
    assert!(data.join("fastcon/cache/ac").read_dir().unwrap().count() >= 2);

    // Editing the source rebuilds cargo and its dependent.
    fs::write(proj.join("src/main.rs"), "fn main() { println!(\"hi again\"); }\n").unwrap();
    let fourth = build(&proj, &data);
    assert!(fourth.contains("2 steps: 2 built, 0 cached"), "{fourth}");
    assert_eq!(fs::read_to_string(proj.join("greeting.txt")).unwrap(), "hi again\n");
    let _ = fs::remove_dir_all(&tmp);
}
