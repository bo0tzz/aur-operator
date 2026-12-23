//! The `controller` and `add-host` subcommands.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::routing::get;

use super::job::JobConfig;
use super::metrics::Metrics;
use super::planner::{Planner, PlannerConfig};
use super::resolve::Resolver;
use super::schedule::Retries;
use super::sources::{BUILTIN, SourceSpec};
use super::{Settings, Stores};
use crate::intake::{self, KubeBackend};

fn parse_secs(s: &str) -> Result<Duration, std::num::ParseIntError> {
    s.parse().map(Duration::from_secs)
}

#[derive(clap::Args)]
pub struct ControllerArgs {
    /// Address intake listens on, for the hosts' reports.
    #[arg(long, env = "CONTROLLER_LISTEN", default_value = "0.0.0.0:8081")]
    listen: SocketAddr,
    /// Address `/metrics` is served on.
    #[arg(long, env = "CONTROLLER_METRICS_LISTEN", default_value = "0.0.0.0:9090")]
    metrics_listen: SocketAddr,
    /// The builder image the build Jobs run.
    #[arg(
        long,
        env = "CONTROLLER_BUILDER_IMAGE",
        default_value = "ghcr.io/bo0tzz/aur-operator-builder:latest"
    )]
    builder_image: String,
    /// The publisher's in-cluster base URL: builders upload to it and install dependencies from its repos.
    #[arg(
        long,
        env = "CONTROLLER_PUBLISHER_URL",
        default_value = "http://aur-operator-publisher:8080"
    )]
    publisher_url: String,
    /// A ReadWriteMany PVC for the builds' source and ccache caches. Unset: no caches.
    #[arg(long, env = "CONTROLLER_CACHE_CLAIM")]
    cache_claim: Option<String>,
    /// At most this many builds run at once.
    #[arg(long, env = "CONTROLLER_MAX_CONCURRENT_BUILDS", default_value_t = 2)]
    max_concurrent_builds: usize,
    /// Tries per upstream state before waiting for a new one.
    #[arg(long, env = "CONTROLLER_MAX_ATTEMPTS", default_value_t = 3)]
    max_attempts: u32,
    /// Seconds to wait after the first failure; each later one waits 4 times longer.
    #[arg(long, env = "CONTROLLER_RETRY_BACKOFF", default_value = "300", value_parser = parse_secs)]
    retry_backoff: Duration,
    /// Seconds between checks of the AUR and the PKGBUILD repos for updates.
    #[arg(long, env = "CONTROLLER_POLL_INTERVAL", default_value = "900", value_parser = parse_secs)]
    poll_interval: Duration,
    /// Seconds an unwanted Package is kept before it is deleted.
    #[arg(long, env = "CONTROLLER_UNWANTED_GRACE", default_value = "1209600", value_parser = parse_secs)]
    unwanted_grace: Duration,
    /// The AUR's base URL; packages are cloned from `{aur_url}/{pkgbase}.git`.
    #[arg(long, env = "CONTROLLER_AUR_URL", default_value = "https://aur.archlinux.org")]
    aur_url: String,
    /// The AUR RPC endpoint.
    #[arg(
        long,
        env = "CONTROLLER_AUR_RPC_URL",
        default_value = "https://aur.archlinux.org/rpc/"
    )]
    aur_rpc_url: String,
    /// The mirror the official sync databases come from, with `$repo` and `$arch`.
    #[arg(
        long,
        env = "CONTROLLER_MIRROR",
        default_value = "https://geo.mirror.pkgbuild.com/$repo/os/$arch"
    )]
    mirror: String,
    /// Scratch space: sync databases and clones.
    #[arg(long, env = "CONTROLLER_STATE_DIR", default_value = "/var/lib/aur-operator")]
    state_dir: PathBuf,
    /// The repo holding the reporter's PKGBUILD (the built-in source).
    #[arg(
        long,
        env = "CONTROLLER_BUILTIN_SOURCE_URL",
        default_value = "https://github.com/bo0tzz/aur-operator.git"
    )]
    builtin_source_url: String,
    #[arg(long, env = "CONTROLLER_BUILTIN_SOURCE_REF", default_value = "main")]
    builtin_source_ref: String,
    #[arg(long, env = "CONTROLLER_BUILTIN_SOURCE_PATH", default_value = "packaging")]
    builtin_source_path: String,
    /// Don't build the reporter into every profile's repo.
    #[arg(long, env = "CONTROLLER_NO_BUILTIN_SOURCE")]
    no_builtin_source: bool,
    /// The Secret mapping host token hashes to host names.
    #[arg(long, env = "CONTROLLER_TOKENS_SECRET", default_value = "aur-operator-hosts")]
    tokens_secret: String,
}

#[derive(clap::Args)]
pub struct AddHostArgs {
    /// The host name, a DNS label.
    host: String,
    #[arg(long, env = "CONTROLLER_TOKENS_SECRET", default_value = "aur-operator-hosts")]
    tokens_secret: String,
}

/// Prints a new token for a host and stores its hash; the host's old tokens stop working.
pub async fn add_host(args: AddHostArgs) -> anyhow::Result<()> {
    let client = kube::Client::try_default().await.context("connecting to Kubernetes")?;
    let namespace = client.default_namespace().to_owned();
    let token = intake::add_host(client, &namespace, &args.tokens_secret, &args.host).await?;
    println!("{token}");
    Ok(())
}

pub async fn run(args: ControllerArgs) -> anyhow::Result<()> {
    let client = kube::Client::try_default().await.context("connecting to Kubernetes")?;
    let namespace = client.default_namespace().to_owned();
    let scratch = args.state_dir.join("scratch");
    // Clones are per round; whatever a crash left behind is garbage.
    let _ = tokio::fs::remove_dir_all(&scratch).await;
    tokio::fs::create_dir_all(&scratch)
        .await
        .with_context(|| format!("creating {}", scratch.display()))?;
    let resolver = Resolver::start(args.state_dir.join("sync"), args.mirror, args.aur_rpc_url)?;
    let builtin = (!args.no_builtin_source).then(|| SourceSpec {
        name: BUILTIN.to_owned(),
        url: args.builtin_source_url,
        git_ref: args.builtin_source_ref,
        path: args.builtin_source_path,
        depth: 1,
        priority: i32::MAX,
    });
    let planner = Planner::new(
        client.clone(),
        namespace.clone(),
        resolver,
        PlannerConfig {
            aur_url: args.aur_url,
            builtin,
            unwanted_grace: args.unwanted_grace,
            scratch,
        },
    );
    let settings = Settings {
        job: JobConfig {
            builder_image: args.builder_image,
            publisher_url: args.publisher_url,
            cache_claim: args.cache_claim,
        },
        retries: Retries {
            max_attempts: args.max_attempts.max(1),
            backoff: args.retry_backoff,
        },
        max_concurrent_builds: args.max_concurrent_builds,
        poll_interval: args.poll_interval,
    };
    let metrics = Metrics::default();
    let (stores_tx, stores_rx) = tokio::sync::watch::channel::<Option<Stores>>(None);

    let backend = Arc::new(KubeBackend {
        client: client.clone(),
        namespace: namespace.clone(),
        tokens_secret: args.tokens_secret,
        stores: stores_rx.clone(),
    });
    let intake_app = intake::router(backend).layer(tower_http::trace::TraceLayer::new_for_http());
    let intake_listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen = %args.listen, namespace, "intake listening");
    let m = metrics.clone();
    let metrics_app = axum::Router::new()
        .route("/metrics", get(move || async move { m.encode() }))
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/readyz",
            get(move || {
                let ready = stores_rx.borrow().is_some();
                async move {
                    if ready {
                        (axum::http::StatusCode::OK, "ok")
                    } else {
                        (axum::http::StatusCode::SERVICE_UNAVAILABLE, "waiting for the watches\n")
                    }
                }
            }),
        );
    let metrics_listener = tokio::net::TcpListener::bind(args.metrics_listen).await?;

    tokio::select! {
        r = super::run(client, namespace, settings, planner, metrics, stores_tx) => r,
        r = axum::serve(intake_listener, intake_app).into_future() => r.context("intake stopped"),
        r = axum::serve(metrics_listener, metrics_app).into_future() => r.context("metrics stopped"),
        _ = shutdown() => Ok(()),
    }
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
