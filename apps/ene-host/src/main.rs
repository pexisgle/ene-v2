//! The `ene-host` binary: parse the command line, then serve or manage.

mod cli;

use clap::Parser;
use cli::HostArgs;
use ene_host::paths::HostDirs;
use ene_host::{HostConfig, HostServer};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = HostArgs::parse();
    init_tracing();
    match &args.command {
        Some(command) => {
            let dirs = HostDirs::resolve(args.state_dir.as_deref(), args.runtime_dir.as_deref())?;
            command.run(&dirs).await
        }
        None => serve(args.try_into()?).await,
    }
}

/// Runs the host until the person stops it with `ctrl_c` or a signal.
async fn serve(config: HostConfig) -> anyhow::Result<()> {
    let discovery = config.dirs.discovery_file();
    let host = HostServer::start(config).await?;
    tracing::info!(
        url = %host.base_url,
        client = %host.local_client_id,
        discovery = %discovery.display(),
        "ene-host is ready; the discovery file holds this device's token"
    );
    // `ctrl_c` is how a foreground host is stopped.
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(%error, "no shutdown signal could be awaited");
    }
    host.stop().await;
    Ok(())
}

/// `RUST_LOG`, or a quiet default that still says when the host is ready.
fn init_tracing() {
    use tracing_subscriber::{EnvFilter, layer::SubscriberExt as _, util::SubscriberInitExt as _};

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,ene_host_kernel=info"));
    if let Err(error) = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .try_init()
    {
        eprintln!("logging was set up twice: {error}");
    }
}
