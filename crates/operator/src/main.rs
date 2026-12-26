//! The aur-operator binary. Intake, controller and publisher are modules of it
//! (`docs/design.md` § Pieces).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};

mod controller;
mod intake;
mod lease;
mod names;
mod publisher;
mod telemetry;

// glibc keeps the memory of the AUR metadata archive after a planning round
// drops it; jemalloc's background thread gives it back to the system.
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use publisher::cluster::KubeCluster;
use publisher::lock::{PUBLISHER_LEASE, RepoLock};
use publisher::signing_key;
use publisher::store::Store;
use publisher::tools::Gpg;
use publisher::{Config, Publisher};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// How to write logs.
    #[arg(long, env = "LOG_FORMAT", value_enum, default_value_t, global = true)]
    log_format: telemetry::LogFormat,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Receive builds, sign them, run repo-add and serve the repo.
    Publisher(PublisherArgs),
    /// Intake and the controller: take reports, derive Packages, run builds.
    Controller(Box<controller::cli::ControllerArgs>),
}

#[derive(clap::Args)]
struct PublisherArgs {
    /// Address to listen on.
    #[arg(long, env = "PUBLISHER_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
    /// Address `/metrics` is served on.
    #[arg(long, env = "PUBLISHER_METRICS_LISTEN", default_value = "0.0.0.0:9090")]
    metrics_listen: SocketAddr,
    /// The store: a volume shared by all publisher replicas.
    #[arg(long, env = "PUBLISHER_DATA_DIR", default_value = "/data")]
    data_dir: PathBuf,
    /// A file with the secret signing key (one key, no passphrase). Unset: the key
    /// in `--signing-key-secret`.
    #[arg(long, env = "PUBLISHER_SIGNING_KEY")]
    signing_key: Option<PathBuf>,
    /// The Secret that holds the signing key. The publisher generates the key
    /// and creates the Secret if it doesn't exist.
    #[arg(
        long,
        env = "PUBLISHER_SIGNING_KEY_SECRET",
        default_value = "aur-operator-signing-key"
    )]
    signing_key_secret: String,
    /// Where to keep the keyring. Each start makes a new one in it, from the key.
    #[arg(long, env = "PUBLISHER_GNUPGHOME", default_value = "/tmp/aur-operator-gnupg")]
    gnupg_home: PathBuf,
    /// The public base URL, shown in /pacman/setup. Default: https:// and the request's Host.
    #[arg(long, env = "PUBLISHER_BASE_URL")]
    base_url: Option<String>,
    /// How often to check the published artifacts against the disk.
    #[arg(long, env = "PUBLISHER_AUDIT_INTERVAL", default_value = "3600", value_parser = parse_secs)]
    audit_interval: Duration,
}

/// How often the publisher looks for deleted Packages to drop from the repo.
const DROP_DELETED_INTERVAL: Duration = Duration::from_secs(60);

fn parse_secs(s: &str) -> Result<Duration, String> {
    match s.parse::<u64>() {
        Ok(0) => Err("must be at least 1 second".into()),
        Ok(n) => Ok(Duration::from_secs(n)),
        Err(e) => Err(e.to_string()),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let service = match cli.command {
        Command::Publisher(_) => "aur-operator-publisher",
        Command::Controller(_) => "aur-operator-controller",
    };
    let provider = telemetry::init(cli.log_format, service);
    let result = match cli.command {
        Command::Publisher(args) => run_publisher(args).await,
        Command::Controller(args) => controller::cli::run(*args).await,
    };
    if let Some(provider) = provider {
        let flushed = tokio::task::spawn_blocking(move || provider.shutdown()).await;
        if let Ok(Err(e)) = flushed {
            eprintln!("exporting the last spans: {e}");
        }
    }
    result
}

async fn run_publisher(args: PublisherArgs) -> anyhow::Result<()> {
    let client = kube::Client::try_default().await.context("connecting to Kubernetes")?;
    let namespace = client.default_namespace().to_owned();
    let store = Store::new(&args.data_dir);
    let gpg = match &args.signing_key {
        Some(file) => Gpg::import(&args.gnupg_home, file).await,
        None => {
            let secrets = kube::Api::namespaced(client.clone(), &namespace);
            let key = signing_key::load_or_create(&secrets, &args.signing_key_secret, &store.repo_root()).await?;
            tokio::fs::create_dir_all(&args.gnupg_home).await?;
            let mut file = tempfile::NamedTempFile::new_in(&args.gnupg_home)?;
            std::io::Write::write_all(&mut file, key.as_bytes())?;
            Gpg::import(&args.gnupg_home, file.path()).await
        }
    }
    .context("importing the signing key")?;
    signing_key::check_matches_published(&gpg, &store.key_path()).await?;
    let public_key = gpg.export_public().await?;
    tracing::info!(fingerprint = gpg.fingerprint(), namespace, "signing key loaded");

    let config = Config {
        namespace: namespace.clone(),
        base_url: args.base_url,
        fingerprint: gpg.fingerprint().to_owned(),
    };
    let identity = lease::identity("aur-operator-publisher");
    let lock = RepoLock::with_lease(lease::Elector::new(
        client.clone(),
        &namespace,
        PUBLISHER_LEASE,
        identity,
    ));
    let publisher = Arc::new(Publisher::new(
        KubeCluster::new(client, namespace),
        gpg,
        store,
        config,
        lock,
    ));
    publisher.publish_key(&public_key).await?;

    let p = publisher.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(args.audit_interval);
        loop {
            tick.tick().await;
            if let Err(e) = p.ensure_repos().await {
                tracing::error!("creating repo databases: {e:#}");
            }
            if let Err(e) = p.audit().await {
                tracing::error!("checking published artifacts: {e:#}");
            }
        }
    });

    let p = publisher.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(DROP_DELETED_INTERVAL);
        loop {
            tick.tick().await;
            if let Err(e) = p.drop_deleted().await {
                tracing::error!("dropping deleted Packages from the repo: {e:#}");
            }
        }
    });

    let metrics = publisher.metrics.clone();
    let metrics_app =
        axum::Router::new().route("/metrics", axum::routing::get(move || async move { metrics.encode() }));
    let metrics_listener = tokio::net::TcpListener::bind(args.metrics_listen).await?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(metrics_listener, metrics_app).await {
            tracing::error!("serving metrics: {e}");
        }
    });

    let app = publisher::http::router(publisher).layer(tower_http::trace::TraceLayer::new_for_http());
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!(listen = %args.listen, "publisher listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        })
        .await?;
    Ok(())
}
