#![forbid(unsafe_code)]

//! The `ene-host` binary: parse the command line, then serve, reset or manage.

use clap::Parser;
use ene_host::auth::AuthStore;
use ene_host::cli::{ClientAction, Command, HostArgs, PairingAction};
use ene_host::{HostConfig, HostServer};
use ene_store::CoreStore;
use std::path::Path;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt as _, util::SubscriberInitExt as _};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = HostArgs::parse();
    init_tracing();
    let state_dir = args.state_dir()?;
    let runtime_dir = args.runtime_dir(&state_dir);
    if args.reset_history {
        return reset_history(&state_dir).await;
    }
    match args.command.clone() {
        Some(command) => manage(&command, &state_dir, &runtime_dir).await,
        None => serve(args, state_dir, runtime_dir).await,
    }
}

/// Runs the host until the person stops it with `ctrl_c` or a signal.
async fn serve(
    args: HostArgs,
    state_dir: std::path::PathBuf,
    runtime_dir: std::path::PathBuf,
) -> anyhow::Result<()> {
    let config = HostConfig {
        bind: args.socket_addr()?,
        state_dir: state_dir.clone(),
        runtime_dir: runtime_dir.clone(),
        secrets: args.secrets(&state_dir),
        assets_dir: args.assets(),
        allowed_hosts: split(&args.allowed_hosts),
        allowed_origins: split(&args.allowed_origins),
        extra_plugins: Vec::new(),
        disconnect_grace: std::time::Duration::from_secs(30),
    };
    let host = HostServer::start(config).await?;
    tracing::info!(
        url = %host.base_url,
        client = %host.local_client_id,
        discovery = %runtime_dir.join("connection.json").display(),
        "ene-host is ready; the discovery file holds this device's token"
    );
    shutdown_signal().await;
    host.stop().await;
    Ok(())
}

/// Waits for `ctrl_c`, which is how a foreground host is stopped.
async fn shutdown_signal() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(%error, "no shutdown signal could be awaited");
    }
}

/// Physically erases every conversation and reports what is left.
async fn reset_history(state_dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let store = CoreStore::open(state_dir).await?;
    store.erase_conversation_history(None).await?;
    tracing::info!("every conversation is erased; settings and usage are kept");
    Ok(())
}

/// Runs one headless management command.
async fn manage(command: &Command, state_dir: &Path, runtime_dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let store = CoreStore::open(state_dir).await?;
    let auth = AuthStore::with_token_dir(store, runtime_dir);
    match command {
        Command::Pairings { action } => pairings(&auth, action).await,
        Command::Clients { action } => clients(&auth, action).await,
    }
}

/// Lists or approves pairing applications.
async fn pairings(auth: &AuthStore, action: &PairingAction) -> anyhow::Result<()> {
    match action {
        PairingAction::List => {
            for (pairing_id, record) in auth.pairings().await? {
                println!(
                    "{pairing_id}\tcode {}\t{:?}\t{}\t{}\texpires {}",
                    record.sas_code(&pairing_id),
                    record.status,
                    record.client_id,
                    record.label,
                    record.expires_at
                );
            }
        }
        PairingAction::Approve { id } => {
            let code = auth.pairing_code(id).await?;
            auth.approve_pairing(id).await?;
            println!("approved {id}; the code the device shows is {code}");
        }
    }
    Ok(())
}

/// Lists or revokes paired devices.
async fn clients(auth: &AuthStore, action: &ClientAction) -> anyhow::Result<()> {
    match action {
        ClientAction::List => {
            for client in auth.list_clients().await? {
                println!(
                    "{}\t{}\t{:?}\tpaired {}",
                    client.client_id, client.label, client.roles, client.paired_at
                );
            }
        }
        ClientAction::Revoke { client_id } => {
            let client_id = HostArgs::client_id_of(client_id);
            auth.revoke_client(&client_id).await?;
            println!("revoked {client_id}");
        }
    }
    Ok(())
}

/// A comma-separated list, trimmed and without empty entries.
fn split(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `RUST_LOG`, or a quiet default that still says when the host is ready.
fn init_tracing() {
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
