//! The aur-operator binary. Intake, controller and publisher are modules of it
//! (`docs/design.md` § Pieces); so far only the publisher exists.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

mod publisher;

use publisher::cluster::KubeCluster;
use publisher::store::Store;
use publisher::tools::Gpg;
use publisher::{Config, Publisher};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Receive builds, sign them, run repo-add and serve the repo.
    Publisher(PublisherArgs),
}

#[derive(clap::Args)]
struct PublisherArgs {
    /// Address to listen on.
    #[arg(long, env = "PUBLISHER_LISTEN", default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
    /// The store: a volume mounted read-write only here.
    #[arg(long, env = "PUBLISHER_DATA_DIR", default_value = "/data")]
    data_dir: PathBuf,
    /// The secret signing key (one key, no passphrase), e.g. mounted from a Secret.
    #[arg(long, env = "PUBLISHER_SIGNING_KEY")]
    signing_key: PathBuf,
    /// Where to keep the keyring. It is rebuilt from the key at every start.
    #[arg(long, env = "PUBLISHER_GNUPGHOME", default_value = "/tmp/aur-operator-gnupg")]
    gnupg_home: PathBuf,
    /// The public base URL, shown in /setup. Default: https:// and the request's Host.
    #[arg(long, env = "PUBLISHER_BASE_URL")]
    base_url: Option<String>,
    /// The largest single upload, in bytes.
    #[arg(long, env = "PUBLISHER_MAX_UPLOAD_BYTES", default_value_t = 8 << 30)]
    max_upload_bytes: u64,
    /// How often to check the published artifacts against the disk.
    #[arg(long, env = "PUBLISHER_AUDIT_INTERVAL", default_value = "3600", value_parser = parse_secs)]
    audit_interval: Duration,
}

fn parse_secs(s: &str) -> Result<Duration, std::num::ParseIntError> {
    s.parse().map(Duration::from_secs)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    match Cli::parse().command {
        Command::Publisher(args) => run_publisher(args).await,
    }
}

async fn run_publisher(args: PublisherArgs) -> anyhow::Result<()> {
    let client = kube::Client::try_default().await.context("connecting to Kubernetes")?;
    let namespace = client.default_namespace().to_owned();
    let gpg = Gpg::import(&args.gnupg_home, &args.signing_key)
        .await
        .context("importing the signing key")?;
    let store = Store::new(&args.data_dir);
    let public_key = gpg.export_public().await?;
    tracing::info!(fingerprint = gpg.fingerprint(), namespace, "signing key loaded");

    let config = Config {
        namespace: namespace.clone(),
        base_url: args.base_url,
        max_upload_bytes: args.max_upload_bytes,
        fingerprint: gpg.fingerprint().to_owned(),
    };
    let publisher = Arc::new(Publisher::new(KubeCluster::new(client, namespace), gpg, store, config));
    publisher.publish_key(&public_key).await?;

    // At startup and then every interval: empty databases for new profiles,
    // and the published artifacts against the disk.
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
