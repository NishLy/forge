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

/// Files that a compiler takes in besides its own sources are inputs too.
#[test]
fn every_file_the_compiler_reads_is_an_input() {
    let tmp = std::env::temp_dir().join(format!("forge-e2e-embed-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let data = tmp.join("data");
    let write = |path: &str, text: &str| {
        fs::create_dir_all(tmp.join(path).parent().unwrap()).unwrap();
        fs::write(tmp.join(path), text).unwrap();
    };
    write("rs/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nlib = { path = \"lib\" }\n[workspace]\nmembers = [\"lib\"]\n");
    write("rs/src/main.rs", "fn main() { print!(\"{}{}{}\", include_str!(\"../text.txt\"), lib::NAME, env!(\"FROM_CONFIG\")); }\n");
    write("rs/text.txt", "1");
    write("rs/lib/Cargo.toml", "[package]\nname = \"lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
    write("rs/lib/src/lib.rs", "pub const NAME: &str = \"1\";\n");
    write("rs/.cargo/config.toml", "[env]\nFROM_CONFIG = \"1\"\n");
    assert!(Command::new("cargo").arg("generate-lockfile").current_dir(tmp.join("rs")).status().unwrap().success());
    write("go/go.mod", "module app\n\ngo 1.21\n");
    write("go/main.go", "package main\n\nimport _ \"embed\"\n\n//go:embed text.txt\nvar a string\n\n//go:embed .well-known/x\nvar b string\n\nfunc main() { print(a, b) }\n");
    write("go/text.txt", "1");
    write("go/.well-known/x", "1");

    let check = |proj: &str, bin: &str, want: &str, edits: &[(&str, &str, &str)]| {
        let proj = tmp.join(proj);
        let run = || {
            let out = Command::new(proj.join(bin)).output().unwrap();
            String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
        };
        build(&proj, &data);
        assert_eq!(run(), want);
        for (file, text, want) in edits {
            fs::write(proj.join(file), text).unwrap();
            build(&proj, &data);
            assert_eq!(run(), *want, "after an edit of {file}");
            assert!(build(&proj, &data).contains(" 0 built, 1 cached"), "nothing changed since");
        }
    };
    check("rs", "target/release/app", "111", &[("text.txt", "2", "211"), ("lib/src/lib.rs", "pub const NAME: &str = \"2\";\n", "221"), (".cargo/config.toml", "[env]\nFROM_CONFIG = \"2\"\n", "222")]);
    if Command::new("go").arg("version").output().is_ok_and(|o| o.status.success()) {
        check("go", "bin/app", "11", &[("text.txt", "2", "21"), (".well-known/x", "2", "22")]);
    } else {
        eprintln!("go not installed: skipping the Go project");
    }
    let _ = fs::remove_dir_all(&tmp);
}
