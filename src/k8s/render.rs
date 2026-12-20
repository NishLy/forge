//! forge.toml -> Kubernetes objects: per service a Deployment, a headless Service (so `name:port`
//! resolves as on the project network), a Service for published ports, a NetworkPolicy for its
//! network rules; and a PVC per named volume.

use crate::config::{Config, Dest, Egress, Service};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const PART_OF: &str = "app.kubernetes.io/part-of";
pub const MANAGED_BY: &str = "app.kubernetes.io/managed-by";

pub struct Manifests {
    /// In apply order: PVCs, NetworkPolicies, Services, Deployments (pods start under their policy).
    pub objects: Vec<Value>,
    pub warnings: Vec<String>,
}

/// The label selector for everything `deploy` made for `project`.
pub fn selector(project: &str) -> String {
    format!("{MANAGED_BY}=forge,{PART_OF}={project}")
}

pub fn render(cfg: &Config, project: &str, ns: &str, images: &[String], service_type: &str) -> Result<Manifests> {
    let mut images: BTreeMap<&str, &str> = images
        .iter()
        .map(|i| i.split_once('=').with_context(|| format!("--image {i:?}: want SERVICE=REF")))
        .collect::<Result<_>>()?;
    if let Some(svc) = images.keys().find(|s| !cfg.services.contains_key(**s)) {
        bail!("--image names unknown service {svc}");
    }
    if let Some(name) = cfg.links.keys().next() {
        bail!("link {name}: forge k8s doesn't do [links]; point the service at the other project's Service instead");
    }
    let labels = |name: &str| json!({"app.kubernetes.io/name": name, PART_OF: project, MANAGED_BY: "forge"});
    let meta = |name: &str| json!({"name": name, "namespace": ns, "labels": labels(name)});
    let pods = |name: &str| json!({"app.kubernetes.io/name": name, PART_OF: project});

    let (mut pvcs, mut policies, mut services, mut deployments, mut warnings) = (vec![], vec![], vec![], vec![], vec![]);
    // volume -> (service, replicas) using it
    let mut claims: BTreeMap<&str, Vec<(&str, u32)>> = BTreeMap::new();
    for (name, s) in &cfg.services {
        if !dns_label(name) || (!s.ports.is_empty() && name.len() > 53) {
            bail!("service {name}: Kubernetes needs a lowercase DNS name (a-z, 0-9, '-', starting with a letter, at most 53 characters)");
        }
        let image = match (images.remove(name.as_str()), &s.image) {
            (Some(i), _) => i,
            // A path is a local rootfs directory, which no cluster can pull.
            (None, Some(i)) if !i.starts_with(['.', '/']) => i,
            _ => bail!("service {name}: is built locally, so the cluster can't pull it; pass --image {name}=REF with a pushed image"),
        };

        let mut container = json!({"name": name, "image": image});
        if !s.cmd.is_empty() {
            container["args"] = json!(s.cmd); // like `forge run`: replaces CMD, keeps ENTRYPOINT
        }
        if !s.env.is_empty() {
            container["env"] = s.env.iter().map(|(k, v)| json!({"name": k, "value": v})).collect();
        }
        let mut limits = json!({});
        if let Some(c) = s.cpus {
            limits["cpu"] = json!(format!("{}m", (c * 1000.0).round().max(1.0)));
        }
        if let Some(m) = s.memory_mb {
            limits["memory"] = json!(format!("{m}Mi"));
        }
        if limits != json!({}) {
            container["resources"] = json!({"limits": limits});
        }
        if !s.cap_add.is_empty() {
            let names: Vec<String> = s.cap_add.iter().map(|c| c.to_ascii_uppercase().trim_start_matches("CAP_").into()).collect();
            container["securityContext"] = json!({"capabilities": {"add": names}});
        }
        if let Some(h) = &s.health {
            let probe = json!({"exec": {"command": h.cmd}, "periodSeconds": h.interval_secs, "failureThreshold": h.retries});
            container["readinessProbe"] = probe.clone();
            container["livenessProbe"] = probe;
        }

        let (mut mounts, mut volumes) = (vec![], vec![]);
        for v in &s.volumes {
            let Some((vol, rest)) = crate::orch::named_volume(v)? else {
                bail!("service {name}: host-path volume {v:?} isn't portable to a cluster; use a named volume (NAME:/path)");
            };
            if !dns_label(vol) {
                bail!("service {name}: volume name {vol:?} must be a lowercase DNS name for its PersistentVolumeClaim");
            }
            let (path, ro) = rest.strip_suffix(":ro").map_or((rest.strip_suffix(":rw").unwrap_or(rest), false), |p| (p, true));
            mounts.push(json!({"name": vol, "mountPath": path, "readOnly": ro}));
            volumes.push(json!({"name": vol, "persistentVolumeClaim": {"claimName": vol}}));
            claims.entry(vol).or_default().push((name, s.replicas));
        }
        if !mounts.is_empty() {
            container["volumeMounts"] = json!(mounts);
        }

        let mut pod = json!({"containers": [container]});
        if !volumes.is_empty() {
            pod["volumes"] = json!(volumes);
        }
        // Kubernetes has no start order. Waiting at pod start until the dependency's headless Service
        // resolves gives forge's semantics: it lists only Ready pods, i.e. ones passing `health`.
        // Later outages aren't covered, as in forge. getent (musl, in alpine's base) honours search domains.
        // shortcut: pulls alpine:3 from Docker Hub, mirror it or make the image a flag for air-gapped clusters.
        if !s.depends_on.is_empty() {
            pod["initContainers"] = s
                .depends_on
                .iter()
                .map(|d| {
                    let wait = format!("until getent hosts {d} >/dev/null; do echo waiting for {d}; sleep 2; done");
                    json!({"name": format!("wait-{d}"), "image": "alpine:3", "command": ["sh", "-c", wait]})
                })
                .collect();
        }
        if s.autoscale.is_some() {
            warnings.push(format!("service {name}: autoscale isn't rendered; the Deployment has {} replicas, so add a HorizontalPodAutoscaler for more", s.replicas));
        }
        let mut spec = json!({
            "replicas": s.replicas,
            "selector": {"matchLabels": pods(name)},
            "template": {"metadata": {"labels": labels(name)}, "spec": pod},
        });
        if !volumes.is_empty() {
            // A ReadWriteOnce volume can't attach to a new pod on another node while the old one holds it.
            spec["strategy"] = json!({"type": "Recreate"});
        }
        deployments.push(json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": meta(name), "spec": spec}));

        // No ports: a headless Service only gives the name DNS records for the Ready pods.
        services.push(json!({"apiVersion": "v1", "kind": "Service", "metadata": meta(name),
            "spec": {"clusterIP": "None", "selector": pods(name)}}));
        let mut ctr_ports = vec![];
        if !s.ports.is_empty() {
            // shortcut: the host IP of `IP:HOST:CTR` is dropped, use loadBalancerSourceRanges if it must restrict.
            let ports: Vec<Value> = s
                .ports
                .iter()
                .map(|p| {
                    let (host, ctr, udp) = crate::parse_port(p).with_context(|| format!("service {name}"))?;
                    let protocol = if udp { "UDP" } else { "TCP" };
                    ctr_ports.push(json!({"port": ctr, "protocol": protocol}));
                    Ok(json!({"name": format!("p{}{}", host.port(), if udp { "u" } else { "" }), "port": host.port(), "targetPort": ctr, "protocol": protocol}))
                })
                .collect::<Result<_>>()?;
            let published = format!("{name}-published");
            services.push(json!({"apiVersion": "v1", "kind": "Service", "metadata": meta(&published),
                "spec": {"type": service_type, "selector": pods(name), "ports": ports}}));
        }

        if let Some(mut spec) = policy(name, s, project, &ctr_ports, &mut warnings)? {
            spec["podSelector"] = json!({"matchLabels": pods(name)});
            policies.push(json!({"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": meta(name), "spec": spec}));
        }
    }
    for (vol, users) in claims {
        let pods: u32 = users.iter().map(|u| u.1).sum();
        if pods > 1 {
            let by: Vec<String> = users.iter().map(|(s, r)| format!("{s} x{r}")).collect();
            warnings.push(format!(
                "volume {vol} is ReadWriteOnce but {pods} pods use it ({}): pods on other nodes can't mount it",
                by.join(", ")
            ));
        }
        // shortcut: fixed 1Gi on the default storage class, add size/class keys to forge.toml when someone needs them.
        pvcs.push(json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": meta(vol),
            "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}}));
    }
    Ok(Manifests { objects: [pvcs, policies, services, deployments].concat(), warnings })
}

/// `ingress`/`internet`/`egress` -> NetworkPolicy spec without its podSelector, None if unrestricted.
/// Without `ingress` the pods stay open to the whole cluster: published Services must reach them.
fn policy(name: &str, s: &Service, project: &str, published: &[Value], warnings: &mut Vec<String>) -> Result<Option<Value>> {
    let (mut types, mut ingress, mut egress) = (vec![], vec![], vec![]);
    if !s.ingress.is_empty() {
        types.push("Ingress");
        ingress.push(json!({"from": [{"podSelector": {"matchLabels": {PART_OF: project},
            "matchExpressions": [{"key": "app.kubernetes.io/name", "operator": "In", "values": s.ingress}]}}]}));
        if !published.is_empty() {
            // As in forge, `ingress` limits other services, not traffic from the published ports.
            ingress.push(json!({"ports": published}));
        }
    }
    if !s.internet || !s.egress.is_empty() {
        types.push("Egress");
        egress.push(json!({"to": [{"podSelector": {"matchLabels": {PART_OF: project}}}]}));
        // shortcut: assumes cluster DNS pods labelled k8s-app=kube-dns in kube-system (kubeadm, kind, GKE, EKS),
        // allow the node-local cache too if the cluster runs one. Unlike forge, it resolves outside names.
        egress.push(json!({"to": [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "kube-system"}},
            "podSelector": {"matchLabels": {"k8s-app": "kube-dns"}}}],
            "ports": [{"port": 53, "protocol": "UDP"}, {"port": 53, "protocol": "TCP"}]}));
        for e in &s.egress {
            let rule = Egress::parse(e)?;
            let mut r = match rule.dest {
                Dest::Net(ip, len) => {
                    let net = u32::from(ip) & u32::MAX.checked_shl(32 - u32::from(len)).unwrap_or(0);
                    json!({"to": [{"ipBlock": {"cidr": format!("{}/{len}", std::net::Ipv4Addr::from(net))}}]})
                }
                // A NetworkPolicy matches addresses only. Failing closed keeps the service's guarantee.
                Dest::Name(n) => {
                    warnings.push(format!(
                        "service {name}: egress {e:?} names a host ({n}), which a NetworkPolicy can't express: \
                         that traffic will be blocked; use an IP/CIDR rule, or an FQDN policy if your CNI has one (e.g. Cilium)"
                    ));
                    continue;
                }
            };
            if let Some(p) = rule.port {
                r["ports"] = json!([{"port": p, "protocol": "TCP"}]); // forge relays TCP only
            }
            egress.push(r);
        }
    }
    let mut spec = json!({"policyTypes": types});
    for (k, rules) in [("ingress", ingress), ("egress", egress)] {
        if !rules.is_empty() {
            spec[k] = json!(rules);
        }
    }
    Ok((!types.is_empty()).then_some(spec))
}

/// RFC 1035 label, what Service names need.
fn dns_label(s: &str) -> bool {
    s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// One `v1 List`, for `kubectl apply -f -`. JSON, not YAML: YAML 1.1 readers (kubectl's included)
/// take an unquoted `yes` or `on`, as YAML 1.2 writers emit them, for booleans.
pub fn to_json(objects: &[Value]) -> Result<String> {
    Ok(serde_json::to_string_pretty(&json!({"apiVersion": "v1", "kind": "List", "items": objects}))? + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example(name: &str) -> Config {
        Config::load(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join(name).join("forge.toml")).unwrap()
    }

    fn find<'a>(m: &'a Manifests, kind: &str, name: &str) -> &'a Value {
        m.objects.iter().find(|o| o["kind"] == kind && o["metadata"]["name"] == name).unwrap_or_else(|| panic!("{kind}/{name}"))
    }

    #[test]
    fn renders_the_demo() {
        let cfg = example("demo");
        let err = render(&cfg, "demo", "ns", &[], "ClusterIP").err().unwrap().to_string();
        assert!(err.contains("--image api=REF"), "{err}");
        let m = render(&cfg, "demo", "ns", &["api=reg.example/api:1".into()], "NodePort").unwrap();
        let kinds: Vec<&str> = m.objects.iter().map(|o| o["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["PersistentVolumeClaim", "Service", "Service", "Service", "Deployment", "Deployment"]);
        assert!(m.warnings.is_empty(), "{:?}", m.warnings);
        for o in &m.objects {
            let l = &o["metadata"]["labels"];
            assert_eq!((&l[PART_OF], &l[MANAGED_BY], &o["metadata"]["namespace"]), (&json!("demo"), &json!("forge"), &json!("ns")));
        }

        let api = find(&m, "Deployment", "api");
        assert_eq!(api["spec"]["replicas"], 2);
        let c = &api["spec"]["template"]["spec"]["containers"][0];
        assert_eq!((&c["image"], &c["args"], &c["env"]), (&json!("reg.example/api:1"), &json!(["/api"]), &json!([{"name": "GREETING", "value": "hello"}])));
        let init = &api["spec"]["template"]["spec"]["initContainers"][0];
        assert!(init["command"][2].as_str().unwrap().contains("getent hosts cache"));
        let published = find(&m, "Service", "api-published");
        assert_eq!(published["spec"]["type"], "NodePort");
        assert_eq!(published["spec"]["ports"], json!([{"name": "p18090", "port": 18090, "targetPort": 8080, "protocol": "TCP"}]));
        assert_eq!(find(&m, "Service", "api")["spec"]["clusterIP"], "None");

        let cache = &find(&m, "Deployment", "cache")["spec"];
        let c = &cache["template"]["spec"]["containers"][0];
        let probe = json!({"exec": {"command": ["redis-cli", "ping"]}, "periodSeconds": 1, "failureThreshold": 5});
        assert_eq!((&c["readinessProbe"], &c["livenessProbe"]), (&probe, &probe));
        assert_eq!(c["volumeMounts"], json!([{"name": "cache", "mountPath": "/data", "readOnly": false}]));
        assert_eq!(cache["strategy"]["type"], "Recreate");
        assert_eq!(find(&m, "PersistentVolumeClaim", "cache")["spec"]["accessModes"], json!(["ReadWriteOnce"]));
        assert!(to_json(&m.objects).unwrap().contains("\"yes\""));
    }

    #[test]
    fn renders_the_firewall_rules() {
        let m = render(&example("firewall"), "fw", "default", &[], "ClusterIP").unwrap();
        assert!(m.objects.iter().all(|o| o["kind"] != "NetworkPolicy" || o["metadata"]["name"] != "web"));
        let [w] = &m.warnings[..] else { panic!("{:?}", m.warnings) };
        assert!(w.contains("example.com:80") && w.contains("blocked"), "{w}");

        let locked = &find(&m, "NetworkPolicy", "locked")["spec"];
        assert_eq!(locked["policyTypes"], json!(["Egress"]));
        assert_eq!(locked["egress"].as_array().unwrap().len(), 2, "project pods + DNS only: the name rule fails closed");
        let offline = &find(&m, "NetworkPolicy", "offline")["spec"];
        assert_eq!(offline["egress"][0]["to"][0]["podSelector"]["matchLabels"][PART_OF], "fw");
        assert_eq!(offline["egress"][1]["ports"][0]["port"], 53);

        let db = &find(&m, "NetworkPolicy", "db")["spec"];
        assert_eq!(db["policyTypes"], json!(["Ingress", "Egress"]));
        assert_eq!(db["ingress"], json!([{"from": [{"podSelector": {"matchLabels": {PART_OF: "fw"},
            "matchExpressions": [{"key": "app.kubernetes.io/name", "operator": "In", "values": ["web"]}]}}]}]));
        assert_eq!(db["podSelector"]["matchLabels"]["app.kubernetes.io/name"], "db");
    }

    #[test]
    fn renders_limits_cidrs_and_shared_volumes() {
        let cfg = Config::parse(
            "[services.a]\nimage='x'\ncpus=0.5\nmemory_mb=256\ncap_add=['cap_net_admin']\nreplicas=2\nvolumes=['data:/d:ro']\negress=['10.1.2.3/8:443','1.1.1.1']\n\
             [services.b]\nimage='y'\nvolumes=['data:/d']\nports=['8080:80']\ningress=['a']",
        )
        .unwrap();
        let m = render(&cfg, "p", "default", &[], "ClusterIP").unwrap();
        let c = &find(&m, "Deployment", "a")["spec"]["template"]["spec"]["containers"][0];
        assert_eq!(c["resources"], json!({"limits": {"cpu": "500m", "memory": "256Mi"}}));
        assert_eq!(c["securityContext"], json!({"capabilities": {"add": ["NET_ADMIN"]}}));
        assert_eq!(c["volumeMounts"][0]["readOnly"], true);
        let egress = &find(&m, "NetworkPolicy", "a")["spec"]["egress"];
        assert_eq!(egress[2], json!({"to": [{"ipBlock": {"cidr": "10.0.0.0/8"}}], "ports": [{"port": 443, "protocol": "TCP"}]}));
        assert_eq!(egress[3], json!({"to": [{"ipBlock": {"cidr": "1.1.1.1/32"}}]}));
        // published ports stay reachable past `ingress`
        assert_eq!(find(&m, "NetworkPolicy", "b")["spec"]["ingress"][1], json!({"ports": [{"port": 80, "protocol": "TCP"}]}));
        assert!(m.warnings[0].contains("volume data is ReadWriteOnce but 3 pods use it (a x2, b x1)"), "{:?}", m.warnings);
    }

    #[test]
    fn rejects_what_a_cluster_cannot_run() {
        let err = |toml: &str, images: &[&str]| {
            let images: Vec<String> = images.iter().map(|s| s.to_string()).collect();
            render(&Config::parse(toml).unwrap(), "p", "default", &images, "ClusterIP").err().unwrap().to_string()
        };
        assert!(err("[services.a]\nimage='x'\nvolumes=['./data:/d']", &[]).contains("host-path"));
        assert!(err("[services.a]\nimage='./rootfs'", &[]).contains("--image a=REF"));
        assert!(err("[services.My_Svc]\nimage='x'", &[]).contains("DNS name"));
        assert!(err("[services.a]\nimage='x'\nvolumes=['My_Vol:/d']", &[]).contains("volume name"));
        assert!(err("[services.a]\nimage='x'", &["b=x"]).contains("unknown service b"));
        assert!(err("[services.a]\nimage='x'", &["a"]).contains("SERVICE=REF"));
    }
}
