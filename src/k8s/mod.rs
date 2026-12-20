//! `forge k8s`: forge.toml as Kubernetes manifests (`render`), applied straight to a cluster's API
//! server with server-side apply (`deploy`, no kubectl needed), plus rollout tracking (`deploy`, `status`).

#[cfg(target_os = "linux")]
mod deploy;
#[cfg(target_os = "linux")]
mod kubeconfig;
#[cfg(target_os = "linux")]
mod render;

use anyhow::Result;
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum Cmd {
    /// Print the project's Kubernetes manifests (a JSON List, for `kubectl apply -f -`); warnings go to stderr.
    Render(RenderArgs),
    /// Apply the manifests to a cluster, prune this project's resources that are gone, and wait for the rollouts.
    Deploy {
        #[command(flatten)]
        render: RenderArgs,
        #[command(flatten)]
        cluster: ClusterArgs,
        /// Give up waiting for the rollouts after this many seconds.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// Build and push each `build =` service without --image to REGISTRY/PREFIX/<project>-<service>, and
        /// deploy it by digest, e.g. --push localhost:5000/me.
        #[arg(long, value_name = "REGISTRY/PREFIX")]
        push: Option<String>,
    },
    /// Show the ready/updated replicas of each of the project's Deployments.
    Status {
        #[command(flatten)]
        project: ProjectArgs,
        #[command(flatten)]
        cluster: ClusterArgs,
    },
}

#[derive(Args)]
pub struct ProjectArgs {
    #[arg(short, long, default_value = "forge.toml")]
    file: PathBuf,
    /// Namespace (default: the file's `namespace`, else the kubeconfig context's, else `default`).
    #[arg(short, long)]
    namespace: Option<String>,
}

#[cfg(target_os = "linux")]
impl ProjectArgs {
    /// `--namespace`, else the file's `namespace`: files of one namespace reach each other's Services there too.
    fn namespace(&self) -> Result<Option<String>> {
        Ok(match &self.namespace {
            Some(n) => Some(n.clone()),
            None => crate::config::Config::load(&self.file)?.namespace,
        })
    }
}

#[derive(Args)]
pub struct RenderArgs {
    #[command(flatten)]
    project: ProjectArgs,
    /// Image the cluster pulls for a service: SERVICE=REF. Required for `build =` services.
    #[arg(long = "image", value_name = "SERVICE=REF")]
    images: Vec<String>,
    /// Type of the Service made for published `ports`.
    #[arg(long, default_value = "ClusterIP", value_parser = ["ClusterIP", "NodePort", "LoadBalancer"])]
    service_type: String,
}

#[derive(Args)]
pub struct ClusterArgs {
    /// kubeconfig context (default: its current-context).
    #[arg(long)]
    context: Option<String>,
    /// kubeconfig file (default: $KUBECONFIG, else ~/.kube/config).
    #[arg(long)]
    kubeconfig: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
pub fn run(cmd: Cmd) -> Result<()> {
    use std::time::Duration;
    // -> (project name, manifests)
    let manifests = |r: &RenderArgs, ns: &str| -> Result<(String, Vec<serde_json::Value>)> {
        let cfg = crate::config::Config::load(&r.project.file)?;
        let name = crate::orch::project(&r.project.file)?.1;
        let m = render::render(&cfg, &name, ns, &r.images, &r.service_type)?;
        for w in &m.warnings {
            eprintln!("warning: {w}");
        }
        Ok((name, m.objects))
    };
    match cmd {
        Cmd::Render(r) => {
            let (_, objects) = manifests(&r, r.project.namespace()?.as_deref().unwrap_or("default"))?;
            print!("{}", render::to_json(&objects)?);
            Ok(())
        }
        Cmd::Deploy { mut render, cluster, timeout, push } => {
            let c = kubeconfig::load(cluster.kubeconfig.as_deref(), cluster.context.as_deref())?;
            if let Some(prefix) = push {
                let cfg = crate::config::Config::load(&render.project.file)?;
                let project = crate::orch::project(&render.project.file)?.1;
                for (svc, _) in cfg.services.iter().filter(|(_, s)| s.build.is_some()) {
                    if render.images.iter().any(|i| i.split_once('=').is_some_and(|(n, _)| n == svc)) {
                        continue;
                    }
                    let (rootfs, img) = crate::image::push::service_image(&render.project.file, svc)?;
                    let pushed = crate::image::push::push_rootfs(&rootfs, &img, &format!("{}/{}:latest", prefix.trim_end_matches('/'), format!("{project}-{svc}").to_ascii_lowercase()))?;
                    eprintln!("pushed {svc}: {pushed}");
                    render.images.push(format!("{svc}={pushed}"));
                }
            }
            let ns = c.namespace_or(render.project.namespace()?.as_deref());
            let (name, objects) = manifests(&render, &ns)?;
            println!("deploying project {name} to {} (context {}), namespace {ns}", c.server, c.context);
            deploy::deploy(&c, &ns, &name, &objects, Duration::from_secs(timeout), Duration::from_secs(2))
        }
        Cmd::Status { project: p, cluster } => {
            let c = kubeconfig::load(cluster.kubeconfig.as_deref(), cluster.context.as_deref())?;
            let ns = c.namespace_or(p.namespace()?.as_deref());
            deploy::status(&c, &ns, &crate::orch::project(&p.file)?.1)
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn run(_: Cmd) -> Result<()> {
    anyhow::bail!("k8s is Linux only for now")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::ProjectArgs;

    #[test]
    fn takes_the_files_namespace_unless_told() {
        let dir = std::env::temp_dir().join(format!("forge-k8s-ns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("forge.toml");
        let args = |ns: Option<&str>| ProjectArgs { file: file.clone(), namespace: ns.map(String::from) };
        std::fs::write(&file, "namespace = 'team-a'\n[services.a]\nimage = 'x'\n").unwrap();
        assert_eq!(args(None).namespace().unwrap().as_deref(), Some("team-a"));
        assert_eq!(args(Some("prod")).namespace().unwrap().as_deref(), Some("prod"));
        std::fs::write(&file, "[services.a]\nimage = 'x'\n").unwrap();
        assert_eq!(args(None).namespace().unwrap(), None, "the kubeconfig's then");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
