//! Server-side apply, prune, and rollout tracking against the API server.

use super::kubeconfig::Cluster;
use super::render::selector;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Kinds we render, with their API group path and resource name.
const KINDS: [(&str, &str, &str); 4] = [
    ("PersistentVolumeClaim", "/api/v1", "persistentvolumeclaims"),
    ("NetworkPolicy", "/apis/networking.k8s.io/v1", "networkpolicies"),
    ("Service", "/api/v1", "services"),
    ("Deployment", "/apis/apps/v1", "deployments"),
];

fn collection(kind: &str, ns: &str) -> Result<String> {
    let (_, group, plural) = KINDS.iter().find(|k| k.0 == kind).with_context(|| format!("unknown kind {kind}"))?;
    Ok(format!("{group}/namespaces/{ns}/{plural}"))
}

fn list(c: &Cluster, kind: &str, ns: &str, project: &str) -> Result<Vec<Value>> {
    let sel = selector(project).replace('/', "%2F").replace('=', "%3D").replace(',', "%2C");
    let reply = c.call("GET", &format!("{}?labelSelector={sel}", collection(kind, ns)?), None)?;
    Ok(reply["items"].as_array().cloned().unwrap_or_default())
}

pub fn deploy(c: &Cluster, ns: &str, project: &str, objects: &[Value], timeout: Duration, poll: Duration) -> Result<()> {
    let mut rendered = BTreeSet::new();
    for o in objects {
        let (kind, name) = (o["kind"].as_str().unwrap_or_default(), o["metadata"]["name"].as_str().unwrap_or_default());
        c.call("PATCH", &format!("{}/{name}?fieldManager=fastcon&force=true", collection(kind, ns)?), Some(o))?;
        println!("applied {kind}/{name}");
        rendered.insert((kind, name));
    }
    for (kind, ..) in KINDS {
        for item in list(c, kind, ns, project)? {
            let name = item["metadata"]["name"].as_str().unwrap_or_default();
            if rendered.contains(&(kind, name)) {
                continue;
            }
            if kind == "PersistentVolumeClaim" {
                // Like `fastcon down`, never delete data on our own.
                println!("kept {kind}/{name}: no service uses it any more; delete it yourself if its data can go");
                continue;
            }
            c.call("DELETE", &format!("{}/{name}?propagationPolicy=Background", collection(kind, ns)?), None)?;
            println!("pruned {kind}/{name}");
        }
    }
    let deployments = rendered.iter().filter(|(k, _)| *k == "Deployment").map(|(_, n)| n.to_string()).collect();
    rollout(c, ns, deployments, timeout, poll)
}

/// Poll the Deployments until each has rolled out; fail fast on ProgressDeadlineExceeded.
fn rollout(c: &Cluster, ns: &str, mut pending: Vec<String>, timeout: Duration, poll: Duration) -> Result<()> {
    let start = Instant::now();
    let mut last = BTreeMap::new();
    loop {
        let mut still = vec![];
        for name in pending {
            let d = c.call("GET", &format!("{}/{name}", collection("Deployment", ns)?), None)?;
            match progress(&d).with_context(|| format!("deployment/{name} failed"))? {
                None => println!("deployment/{name}: rolled out"),
                Some(msg) => {
                    if last.get(&name) != Some(&msg) {
                        println!("deployment/{name}: {msg}");
                        last.insert(name.clone(), msg);
                    }
                    still.push(name);
                }
            }
        }
        pending = still;
        if pending.is_empty() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            bail!("timed out after {}s waiting for {}", timeout.as_secs(), pending.join(", "));
        }
        std::thread::sleep(poll);
    }
}

/// What a Deployment still waits for (None = rolled out), the checks of `kubectl rollout status`.
fn progress(d: &Value) -> Result<Option<String>> {
    let st = &d["status"];
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    if let Some(c) = st["conditions"].as_array().into_iter().flatten().find(|c| c["type"] == "Progressing")
        && c["reason"] == "ProgressDeadlineExceeded"
    {
        bail!("ProgressDeadlineExceeded: {}", c["message"].as_str().unwrap_or(""));
    }
    let want = d["spec"]["replicas"].as_u64().unwrap_or(1);
    let (updated, total, available) = (n(&st["updatedReplicas"]), n(&st["replicas"]), n(&st["availableReplicas"]));
    Ok(if n(&st["observedGeneration"]) < n(&d["metadata"]["generation"]) {
        Some("waiting for the controller to see the new spec".into())
    } else if updated < want {
        Some(format!("{updated} of {want} replicas updated"))
    } else if total > updated {
        Some(format!("{} old replicas pending termination", total - updated))
    } else if available < updated {
        Some(format!("{available} of {updated} updated replicas available"))
    } else {
        None
    })
}

pub fn status(c: &Cluster, ns: &str, project: &str) -> Result<()> {
    print!("{}", status_table(c, ns, project)?);
    Ok(())
}

fn status_table(c: &Cluster, ns: &str, project: &str) -> Result<String> {
    let items = list(c, "Deployment", ns, project)?;
    if items.is_empty() {
        return Ok(format!("project {project}: no deployments in namespace {ns}\n"));
    }
    let mut out = format!("{:<24} {:>7} {:>10} {:>9}\n", "DEPLOYMENT", "READY", "UP-TO-DATE", "AVAILABLE");
    for d in items {
        let (s, n) = (&d["status"], |v: &Value| v.as_u64().unwrap_or(0));
        let ready = format!("{}/{}", n(&s["readyReplicas"]), n(&d["spec"]["replicas"]));
        let name = d["metadata"]["name"].as_str().unwrap_or_default();
        out += &format!("{name:<24} {ready:>7} {:>10} {:>9}\n", n(&s["updatedReplicas"]), n(&s["availableReplicas"]));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Ok,
        DeadlineExceeded,
        Stuck,
    }

    /// A fake API server on a thread: records every request and plays a Deployment rollout over a few polls.
    fn fake_api(mode: Mode) -> (Cluster, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(vec![]));
        let seen = log.clone();
        std::thread::spawn(move || {
            let mut polls: BTreeMap<String, u64> = BTreeMap::new();
            for conn in listener.incoming() {
                let mut r = BufReader::new(conn.unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let (mut len, mut h) = (0, String::new());
                while r.read_line(&mut h).unwrap() > 2 {
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    h.clear();
                }
                let mut body = vec![0; len];
                r.read_exact(&mut body).unwrap();
                let mut it = line.split_whitespace();
                let (method, path) = (it.next().unwrap().to_string(), it.next().unwrap().to_string());
                let (route, query) = path.split_once('?').unwrap_or((&path, ""));
                let name = route.rsplit('/').next().unwrap().to_string();
                let reply = match (method.as_str(), query) {
                    ("PATCH", _) => {
                        let obj: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(obj["metadata"]["name"], name);
                        json!({})
                    }
                    ("GET", q) if q.starts_with("labelSelector=") => {
                        assert_eq!(q, "labelSelector=app.kubernetes.io%2Fmanaged-by%3Dfastcon%2Capp.kubernetes.io%2Fpart-of%3Ddemo");
                        let names: &[&str] = match name.as_str() {
                            "deployments" => &["api", "cache", "worker"],
                            "services" => &["api", "api-published", "cache", "worker"],
                            "networkpolicies" => &["worker"],
                            _ => &["cache", "olddata"],
                        };
                        let item = |n: &&str| json!({"metadata": {"name": n}, "spec": {"replicas": 2}, "status": {"readyReplicas": 1, "updatedReplicas": 2, "availableReplicas": 1}});
                        json!({"items": names.iter().map(item).collect::<Vec<_>>()})
                    }
                    ("GET", _) => {
                        let n = polls.entry(name.clone()).or_default();
                        *n += 1;
                        let step = if mode == Mode::Stuck { 1 } else { *n };
                        let (obs, total, updated, avail) = [(1, 2, 0, 2), (2, 3, 1, 2), (2, 3, 2, 2), (2, 2, 2, 1)].get(step as usize - 1).copied().unwrap_or((2, 2, 2, 2));
                        let mut d = json!({"metadata": {"name": name, "generation": 2}, "spec": {"replicas": 2},
                            "status": {"observedGeneration": obs, "replicas": total, "updatedReplicas": updated, "availableReplicas": avail}});
                        if mode == Mode::DeadlineExceeded && name == "api" && step >= 3 {
                            d["status"]["conditions"] = json!([{"type": "Progressing", "status": "False", "reason": "ProgressDeadlineExceeded",
                                "message": "ReplicaSet \"api-5d\" has timed out progressing."}]);
                        }
                        d
                    }
                    _ => json!({"kind": "Status", "status": "Success"}),
                };
                seen.lock().unwrap().push(format!("{method} {path}"));
                let reply = reply.to_string();
                let mut conn = r.into_inner();
                write!(conn, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });
        let kubeconfig = format!(
            "current-context: fake\ncontexts: [{{name: fake, context: {{cluster: fake, user: me}}}}]\n\
             clusters: [{{name: fake, cluster: {{server: 'http://{addr}'}}}}]\nusers: [{{name: me, user: {{token: t}}}}]\n"
        );
        (super::super::kubeconfig::parse(&kubeconfig, std::path::Path::new("."), None).unwrap(), log)
    }

    fn demo() -> Vec<Value> {
        let cfg = crate::config::Config::load(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/demo/fastcon.toml")).unwrap();
        super::super::render::render(&cfg, "demo", "ns", &["api=reg.example/api:1".into()], "ClusterIP").unwrap().objects
    }

    #[test]
    fn deploys_prunes_and_waits_for_rollouts() {
        let (c, log) = fake_api(Mode::Ok);
        deploy(&c, "ns", "demo", &demo(), Duration::from_secs(10), Duration::from_millis(1)).unwrap();
        let log = log.lock().unwrap();
        let of = |m: &str| log.iter().filter(|l| l.starts_with(m)).cloned().collect::<Vec<_>>();
        let apply = |p: &str| format!("PATCH {p}?fieldManager=fastcon&force=true");
        assert_eq!(
            of("PATCH"),
            [
                apply("/api/v1/namespaces/ns/persistentvolumeclaims/cache"),
                apply("/api/v1/namespaces/ns/services/api"),
                apply("/api/v1/namespaces/ns/services/api-published"),
                apply("/api/v1/namespaces/ns/services/cache"),
                apply("/apis/apps/v1/namespaces/ns/deployments/api"),
                apply("/apis/apps/v1/namespaces/ns/deployments/cache"),
            ]
        );
        // olddata, a PVC, is kept: its data isn't ours to delete.
        assert_eq!(
            of("DELETE"),
            [
                "DELETE /apis/networking.k8s.io/v1/namespaces/ns/networkpolicies/worker?propagationPolicy=Background",
                "DELETE /api/v1/namespaces/ns/services/worker?propagationPolicy=Background",
                "DELETE /apis/apps/v1/namespaces/ns/deployments/worker?propagationPolicy=Background",
            ]
        );
        let polls = log.iter().filter(|l| *l == "GET /apis/apps/v1/namespaces/ns/deployments/api").count();
        assert_eq!(polls, 5, "4 steps in progress, then rolled out");
    }

    #[test]
    fn fails_on_deadline_and_timeout() {
        let (c, _) = fake_api(Mode::DeadlineExceeded);
        let err = format!("{:#}", deploy(&c, "ns", "demo", &demo(), Duration::from_secs(10), Duration::from_millis(1)).unwrap_err());
        assert!(err.contains("deployment/api failed: ProgressDeadlineExceeded: ReplicaSet"), "{err}");

        let (c, _) = fake_api(Mode::Stuck);
        let err = deploy(&c, "ns", "demo", &demo(), Duration::from_millis(50), Duration::from_millis(5)).unwrap_err().to_string();
        assert!(err.contains("timed out after 0s waiting for api, cache"), "{err}");
    }

    #[test]
    fn shows_status() {
        let (c, _) = fake_api(Mode::Ok);
        let t = status_table(&c, "ns", "demo").unwrap();
        assert!(t.lines().nth(1).unwrap().split_whitespace().eq(["api", "1/2", "2", "1"]), "{t}");
    }

    #[test]
    fn reads_rollout_progress() {
        let d = |obs, total, updated, avail| json!({"metadata": {"generation": 3}, "spec": {"replicas": 3},
            "status": {"observedGeneration": obs, "replicas": total, "updatedReplicas": updated, "availableReplicas": avail}});
        assert!(progress(&d(2, 3, 3, 3)).unwrap().unwrap().contains("controller"));
        assert_eq!(progress(&d(3, 4, 1, 3)).unwrap().unwrap(), "1 of 3 replicas updated");
        assert_eq!(progress(&d(3, 4, 3, 3)).unwrap().unwrap(), "1 old replicas pending termination");
        assert_eq!(progress(&d(3, 3, 3, 2)).unwrap().unwrap(), "2 of 3 updated replicas available");
        assert_eq!(progress(&d(3, 3, 3, 3)).unwrap(), None);
        assert_eq!(progress(&json!({"metadata": {"generation": 1}, "spec": {"replicas": 0}, "status": {"observedGeneration": 1}})).unwrap(), None);
    }
}
