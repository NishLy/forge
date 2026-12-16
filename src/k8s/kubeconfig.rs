//! Just enough of kubeconfig to reach an API server: server, CA, bearer token or client certificate.

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;
use ureq::tls::{Certificate, ClientCert, PemItem, PrivateKey, RootCerts, TlsConfig};

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Kubeconfig {
    #[serde(default)]
    current_context: String,
    #[serde(default)]
    contexts: Vec<Named<Ctx>>,
    #[serde(default)]
    clusters: Vec<Named<ClusterEntry>>,
    #[serde(default)]
    users: Vec<Named<User>>,
}

#[derive(Deserialize)]
struct Named<T> {
    name: String,
    #[serde(alias = "context", alias = "cluster", alias = "user")]
    item: T,
}

#[derive(Deserialize)]
struct Ctx {
    cluster: String,
    #[serde(default)]
    user: String,
    namespace: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ClusterEntry {
    server: String,
    certificate_authority: Option<PathBuf>,
    certificate_authority_data: Option<String>,
    #[serde(default)]
    insecure_skip_tls_verify: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct User {
    token: Option<String>,
    client_certificate: Option<PathBuf>,
    client_certificate_data: Option<String>,
    client_key: Option<PathBuf>,
    client_key_data: Option<String>,
    exec: Option<yaml_serde::Value>,
    auth_provider: Option<yaml_serde::Value>,
}

/// A connection to one API server.
pub struct Cluster {
    pub server: String,
    pub context: String,
    namespace: Option<String>,
    token: Option<String>,
    agent: ureq::Agent,
}

/// `path`, else $KUBECONFIG, else ~/.kube/config; `context`, else its current-context.
pub fn load(path: Option<&Path>, context: Option<&str>) -> Result<Cluster> {
    let path = match (path, std::env::var_os("KUBECONFIG")) {
        (Some(p), _) => p.to_path_buf(),
        // shortcut: only the first file of a `:`-separated $KUBECONFIG, merge them if people keep several.
        (None, Some(k)) if !k.is_empty() => std::env::split_paths(&k).next().unwrap_or_default(),
        _ => PathBuf::from(std::env::var_os("HOME").context("HOME unset")?).join(".kube/config"),
    };
    let text = std::fs::read_to_string(&path).with_context(|| format!("read kubeconfig {}", path.display()))?;
    parse(&text, path.parent().unwrap_or(Path::new(".")), context).with_context(|| format!("kubeconfig {}", path.display()))
}

/// Relative file paths in the kubeconfig are relative to `dir`, its directory.
pub fn parse(text: &str, dir: &Path, context: Option<&str>) -> Result<Cluster> {
    let kc: Kubeconfig = yaml_serde::from_str(text)?;
    let ctx_name = context.unwrap_or(&kc.current_context);
    if ctx_name.is_empty() {
        bail!("no current-context; pass --context");
    }
    let ctx = &kc.contexts.iter().find(|c| c.name == ctx_name).with_context(|| format!("no context {ctx_name:?}"))?.item;
    let cl = &kc.clusters.iter().find(|c| c.name == ctx.cluster).with_context(|| format!("no cluster {:?}", ctx.cluster))?.item;
    let none = User::default();
    let user = match &ctx.user[..] {
        "" => &none,
        u => &kc.users.iter().find(|x| x.name == u).with_context(|| format!("no user {u:?}"))?.item,
    };
    if user.exec.is_some() || user.auth_provider.is_some() {
        // shortcut: no credential plugins (EKS/GKE/AKS logins), run the plugin and pass its token as a `token:` user meanwhile.
        bail!("user {:?} uses an exec/auth-provider credential plugin, which forge doesn't run; use a token or client certificate", ctx.user);
    }
    let read = |data: &Option<String>, file: &Option<PathBuf>, what: &str| -> Result<Option<Vec<u8>>> {
        Ok(match (data, file) {
            (Some(d), _) => Some(STANDARD.decode(d.trim()).with_context(|| format!("{what}-data: bad base64"))?),
            (None, Some(f)) => Some(std::fs::read(dir.join(f)).with_context(|| format!("{what} {}", dir.join(f).display()))?),
            (None, None) => None,
        })
    };

    let mut tls = TlsConfig::builder().disable_verification(cl.insecure_skip_tls_verify);
    if let Some(ca) = read(&cl.certificate_authority_data, &cl.certificate_authority, "certificate-authority")? {
        tls = tls.root_certs(RootCerts::new_with_certs(&certs(&ca).context("certificate-authority")?));
    }
    let cert = read(&user.client_certificate_data, &user.client_certificate, "client-certificate")?;
    let key = read(&user.client_key_data, &user.client_key, "client-key")?;
    match (cert, key) {
        (Some(c), Some(k)) => {
            let key = PrivateKey::from_pem(&k).context("client-key")?;
            tls = tls.client_cert(Some(ClientCert::new_with_certs(&certs(&c).context("client-certificate")?, key)));
        }
        (None, None) => {}
        _ => bail!("user {:?}: client certificate and key go together", ctx.user),
    }
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .tls_config(tls.build())
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    Ok(Cluster { server: cl.server.trim_end_matches('/').to_string(), context: ctx_name.to_string(), namespace: ctx.namespace.clone(), token: user.token.clone(), agent })
}

fn certs(pem: &[u8]) -> Result<Vec<Certificate<'static>>> {
    let mut out = vec![];
    for item in ureq::tls::parse_pem(pem) {
        if let PemItem::Certificate(c) = item? {
            out.push(c);
        }
    }
    if out.is_empty() {
        bail!("no PEM certificate found");
    }
    Ok(out)
}

impl Cluster {
    /// `-n`, else the context's namespace, else `default`.
    pub fn namespace_or(&self, flag: Option<&str>) -> String {
        flag.or(self.namespace.as_deref()).unwrap_or("default").to_string()
    }

    /// One API call; `body` makes it a server-side apply PATCH. The JSON reply, or the server's error message.
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        self.send(method, path, body)?.with_context(|| format!("{method} {path}: HTTP 404: not found"))
    }

    /// The object at `path`, if there is one.
    pub fn find(&self, path: &str) -> Result<Option<Value>> {
        self.send("GET", path, None)
    }

    fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>> {
        let url = format!("{}{path}", self.server);
        let auth = self.token.as_ref().map(|t| format!("Bearer {t}"));
        let resp = match (method, body) {
            ("PATCH", Some(b)) => {
                let mut r = self.agent.patch(&url).content_type("application/apply-patch+yaml");
                if let Some(a) = &auth {
                    r = r.header("Authorization", a);
                }
                r.send(serde_json::to_string(b)?) // JSON is YAML
            }
            ("GET" | "DELETE", None) => {
                let mut r = if method == "GET" { self.agent.get(&url) } else { self.agent.delete(&url) };
                if let Some(a) = &auth {
                    r = r.header("Authorization", a);
                }
                r.header("Accept", "application/json").call()
            }
            _ => bail!("unsupported call {method}"),
        };
        let mut resp = resp.with_context(|| format!("{method} {url}"))?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().with_config().limit(64 << 20).read_to_string()?;
        let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == 404 && method == "GET" {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            let msg = json["message"].as_str().unwrap_or(text.trim());
            bail!("{method} {path}: HTTP {status}: {msg}");
        }
        Ok(Some(json))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBbzCCARWgAwIBAgIURjLNfIBhbHc3ngMIDTOykGZbC9UwCgYIKoZIzj0EAwIw
DDEKMAgGA1UEAwwBdDAgFw0yNjEyMTUwMDIyMDJaGA8yMTI2MTEyMTAwMjIwMlow
DDEKMAgGA1UEAwwBdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABC+puoKKsCAR
tyjAOjlH9mAp8un+ySNKpXNXZVjPovTkrBNz/Kq+fiZSPWXRpgvvBaioFPNFxc+5
+incQszfIOejUzBRMB0GA1UdDgQWBBQLASM0BE9VU7lASzzMZmu+MsYVBTAfBgNV
HSMEGDAWgBQLASM0BE9VU7lASzzMZmu+MsYVBTAPBgNVHRMBAf8EBTADAQH/MAoG
CCqGSM49BAMCA0gAMEUCIQDVMlnz1cb9FVHDLUQv/ewb1KSqMiRR4ZwbCGxMYlQm
oAIgA5wZ4ZvrugTxKuiJCXR99jXc41r0HWj0Vkh/H0d04SI=
-----END CERTIFICATE-----
";
    const KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgs13pvk9tToahovoN
3S0iMiVuie2SyLPnZGOQ/0nq9rKhRANCAAQvqbqCirAgEbcowDo5R/ZgKfLp/skj
SqVzV2VYz6L05KwTc/yqvn4mUj1l0aYL7wWoqBTzRcXPufop3ELM3yDn
-----END PRIVATE KEY-----
";

    fn kubeconfig() -> String {
        let b64 = |s: &str| STANDARD.encode(s);
        format!(
            "apiVersion: v1
kind: Config
current-context: kind-dev
contexts:
- name: kind-dev
  context: {{cluster: kind-dev, user: kind-dev}}
- name: prod
  context: {{cluster: prod, user: robot, namespace: shop}}
- name: gke
  context: {{cluster: prod, user: gcloud}}
clusters:
- name: kind-dev
  cluster:
    server: https://127.0.0.1:6443/
    certificate-authority-data: {}
- name: prod
  cluster: {{server: https://k8s.example:443, certificate-authority: ca.pem, insecure-skip-tls-verify: true}}
users:
- name: kind-dev
  user: {{client-certificate-data: {}, client-key-data: {}}}
- name: robot
  user: {{token: s3cret}}
- name: gcloud
  user: {{exec: {{command: gke-gcloud-auth-plugin}}}}
",
            b64(CERT),
            b64(CERT),
            b64(KEY)
        )
    }

    #[test]
    fn picks_the_context() {
        let dir = Path::new("/nonexistent");
        let kind = parse(&kubeconfig(), dir, None).unwrap();
        assert_eq!((kind.server.as_str(), kind.token.as_deref()), ("https://127.0.0.1:6443", None));
        assert_eq!(kind.namespace_or(None), "default");

        // certificate-authority is a file next to the kubeconfig
        let err = format!("{:#}", parse(&kubeconfig(), dir, Some("prod")).err().unwrap());
        assert!(err.contains("/nonexistent/ca.pem"), "{err}");
        let fixed = kubeconfig().replace("certificate-authority: ca.pem, ", "");
        let prod = parse(&fixed, dir, Some("prod")).unwrap();
        assert_eq!((prod.token.as_deref(), prod.namespace_or(None), prod.namespace_or(Some("x"))), (Some("s3cret"), "shop".into(), "x".into()));

        let err = |ctx| format!("{:#}", parse(&kubeconfig(), dir, Some(ctx)).err().unwrap());
        assert!(err("gke").contains("credential plugin"));
        assert!(err("nope").contains("no context \"nope\""));
        let half = kubeconfig().replace(", client-key-data", ", unused");
        assert!(format!("{:#}", parse(&half, dir, None).err().unwrap()).contains("go together"));
        assert!(certs(KEY.as_bytes()).is_err());
    }
}
