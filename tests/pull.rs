//! Pulls from a registry of our own, while containers run from the image.
//! Needs a rootfs with a shell, e.g. alpine's: FORGE_TEST_ROOTFS=/path/to/alpine cargo test. Skipped when unset.
#![cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

fn blob(blobs: &mut HashMap<String, Vec<u8>>, data: Vec<u8>) -> String {
    let hex: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
    blobs.insert(format!("sha256:{hex}"), data);
    format!("sha256:{hex}")
}

#[test]
fn pull_leaves_running_containers_their_files() {
    let Ok(rootfs) = std::env::var("FORGE_TEST_ROOTFS") else { return eprintln!("FORGE_TEST_ROOTFS unset, skipping") };
    let data = std::env::temp_dir().join(format!("forge-pull-{}", std::process::id()));
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let image = format!("127.0.0.1:{}/app", server.server_addr().to_ip().unwrap().port());

    let mut blobs = HashMap::new();
    let layer = blob(&mut blobs, Command::new(env!("CARGO_BIN_EXE_forge")).args(["unshare", "--", "tar", "-C", &rootfs, "-c", "."]).output().unwrap().stdout);
    let config = blob(&mut blobs, br#"{"config": {}}"#.to_vec());
    let manifest = format!(r#"{{"config": {{"digest": "{config}"}}, "layers": [{{"digest": "{layer}", "mediaType": "x.tar"}}]}}"#);
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let body = blobs.get(req.url().rsplit('/').next().unwrap()).cloned().unwrap_or_else(|| manifest.clone().into_bytes());
            let _ = req.respond(tiny_http::Response::from_data(body));
        }
    });

    let forge = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_forge"));
        c.args(args).env("XDG_DATA_HOME", &data).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.spawn().unwrap()
    };
    let done = |c: std::process::Child| {
        let o = c.wait_with_output().unwrap();
        assert!(o.status.success(), "{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    };
    let copies = || fs::read_dir(data.join("forge/images")).unwrap().count();
    // Started by name after the pulls, so these files must still be there.
    let run = || forge(&["run", &image, "--", "sh", "-c", "sleep 4; cat /etc/alpine-release && ls /bin >/dev/null"]);

    // Both find no image; neither may pull it away from under the other.
    let (a, b) = (run(), run());
    done(a);
    done(b);

    let c = run();
    sleep(Duration::from_secs(1));
    done(forge(&["pull", &image]));
    assert_eq!(copies(), 2, "the old files stay for the running container");
    done(c);
    done(forge(&["pull", &image]));
    assert_eq!(copies(), 1, "and go once it has ended");
    done(forge(&["unshare", "--", "rm", "-rf", data.to_str().unwrap()]));
}
