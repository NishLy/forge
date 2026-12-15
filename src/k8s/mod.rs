//! `fastcon k8s`: fastcon.toml as Kubernetes manifests (`render`), applied straight to a cluster's API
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
    #[arg(short, long, default_value = "fastcon.toml")]
    file: PathBuf,
    /// Namespace (default: the kubeconfig context's, else `default`).
    #[arg(short, long)]
    namespace: Option<String>,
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
            let (_, objects) = manifests(&r, r.project.namespace.as_deref().unwrap_or("default"))?;
            print!("{}", render::to_json(&objects)?);
            Ok(())
        }
        Cmd::Deploy { render, cluster, timeout } => {
            let c = kubeconfig::load(cluster.kubeconfig.as_deref(), cluster.context.as_deref())?;
            let ns = c.namespace_or(render.project.namespace.as_deref());
            let (name, objects) = manifests(&render, &ns)?;
            deploy::deploy(&c, &ns, &name, &objects, Duration::from_secs(timeout), Duration::from_secs(2))
        }
        Cmd::Status { project: p, cluster } => {
            let c = kubeconfig::load(cluster.kubeconfig.as_deref(), cluster.context.as_deref())?;
            let ns = c.namespace_or(p.namespace.as_deref());
            deploy::status(&c, &ns, &crate::orch::project(&p.file)?.1)
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn run(_: Cmd) -> Result<()> {
    anyhow::bail!("k8s is Linux only for now")
}
