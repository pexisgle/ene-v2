//! The command line: optional overrides merged on top of `config.json` and
//! `ENE_*` environment variables via `figment` into `AppConfig`, plus the
//! headless management a host without a presence still needs.
//!
//! [`HostArgs`] is pure `clap` argument parsing; [`HostArgs::to_overrides`]
//! converts the flags into the typed [`CliOverrides`] the config loader
//! merges, so omitted flags never shadow `config.json` or `ENE_*`.

use clap::{Args, Parser, Subcommand, ValueEnum};
use ene_domain::id::ClientId;
use ene_host::auth::AuthStore;
use ene_host::config::{CliOverrides, ServerOverrides};
use ene_host::paths::HostDirs;
use ene_store::CoreStore;
use ene_store::settings::CredentialsMode;
use std::net::SocketAddr;
use std::path::PathBuf;

/// The host binary's arguments.
#[derive(Clone, Debug, Parser)]
#[command(
    name = "ene-host",
    about = "The ene host: HTTP / Control WS server for one person",
    version
)]
pub(crate) struct HostArgs {
    /// Path to `config.json`; defaults to `<state_dir>/config.json` [env: ENE_CONFIG].
    #[arg(long, global = true)]
    pub(crate) config: Option<PathBuf>,
    /// Server-level CLI overrides merged into `AppConfig.server`.
    #[command(flatten)]
    pub(crate) server: ServerArgs,
    /// Manage pairings, devices or history without a running presence.
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

impl HostArgs {
    /// The flags as typed [`CliOverrides`] merged on top of `config.json`
    /// and `ENE_*` env; omitted flags stay `None` and shadow nothing.
    pub(crate) fn to_overrides(&self) -> CliOverrides {
        CliOverrides {
            server: ServerOverrides {
                bind: self.server.bind,
                state_dir: self.server.state_dir.clone(),
                runtime_dir: self.server.runtime_dir.clone(),
                credentials: self.server.credentials.map(|mode| match mode {
                    CliCredentialsMode::Keychain => CredentialsMode::Keychain,
                    CliCredentialsMode::File => CredentialsMode::File,
                    CliCredentialsMode::Memory => CredentialsMode::Memory,
                }),
                assets_dir: self.server.assets_dir.clone(),
                allowed_hosts: self.server.allowed_hosts.clone(),
                allowed_origins: self.server.allowed_origins.clone(),
            },
        }
    }
}

/// Optional CLI overrides matching `AppConfig.server`.
#[derive(Clone, Debug, Default, Args)]
pub(crate) struct ServerArgs {
    /// The address to listen on; defaults to `127.0.0.1:0` [env: ENE_BIND].
    #[arg(long)]
    pub(crate) bind: Option<SocketAddr>,
    /// The state folder; defaults to this platform's data folder [env: ENE_STATE_DIR].
    #[arg(long, global = true)]
    pub(crate) state_dir: Option<PathBuf>,
    /// The private runtime folder; defaults to `<state_dir>/runtime` [env: ENE_RUNTIME_DIR].
    #[arg(long, global = true)]
    pub(crate) runtime_dir: Option<PathBuf>,
    /// Where API keys live; defaults to `keychain` [env: ENE_CREDENTIALS].
    #[arg(long)]
    pub(crate) credentials: Option<CliCredentialsMode>,
    /// The folder holding `assets/characters/*/character.toml` [env: ENE_ASSETS_DIR].
    #[arg(long)]
    pub(crate) assets_dir: Option<PathBuf>,
    /// Comma-separated `Host` authorities trusted besides loopback [env: ENE_ALLOWED_HOSTS].
    #[arg(long, value_delimiter = ',')]
    pub(crate) allowed_hosts: Option<Vec<String>>,
    /// Comma-separated browser origins allowed strict CORS [env: ENE_ALLOWED_ORIGINS].
    #[arg(long, value_delimiter = ',')]
    pub(crate) allowed_origins: Option<Vec<String>>,
}

/// Where the host keeps API keys (CLI `ValueEnum` matching `CredentialsMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum CliCredentialsMode {
    /// The signed-in person's system keychain.
    Keychain,
    /// One owner-only JSON file inside the state folder.
    File,
    /// This process's memory only.
    Memory,
}

/// The headless management commands.
#[derive(Clone, Debug, Subcommand)]
pub(crate) enum Command {
    /// Pairing applications.
    #[command(subcommand)]
    Pairings(PairingAction),
    /// Paired devices.
    #[command(subcommand)]
    Clients(ClientAction),
    /// Conversation history.
    #[command(subcommand)]
    History(HistoryAction),
}

impl Command {
    /// Runs one headless management command.
    pub(crate) async fn run(&self, dirs: &HostDirs) -> anyhow::Result<()> {
        std::fs::create_dir_all(&dirs.state)?;
        let store = CoreStore::open(&dirs.state).await?;
        let auth = AuthStore::new(store.clone(), dirs);
        match self {
            Self::Pairings(action) => action.run(&auth).await,
            Self::Clients(action) => action.run(&auth).await,
            Self::History(action) => action.run(&store).await,
        }
    }
}

/// What to do with a pairing application.
#[derive(Clone, Debug, Subcommand)]
pub(crate) enum PairingAction {
    /// Show every waiting and approved application.
    List,
    /// Approve one by id, as the person would on a presence.
    Approve {
        /// The `pairing_id` the device was given.
        id: String,
    },
}

impl PairingAction {
    /// Lists or approves pairing applications.
    async fn run(&self, auth: &AuthStore) -> anyhow::Result<()> {
        match self {
            Self::List => {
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
            Self::Approve { id } => {
                let code = auth.pairing_code(id).await?;
                auth.approve_pairing(id).await?;
                println!("approved {id}; the code the device shows is {code}");
            }
        }
        Ok(())
    }
}

/// What to do with a paired device.
#[derive(Clone, Debug, Subcommand)]
pub(crate) enum ClientAction {
    /// Show every paired device.
    List,
    /// Revoke one device's token.
    Revoke {
        /// The device's `client_id`.
        client_id: String,
    },
}

impl ClientAction {
    /// Lists or revokes paired devices.
    async fn run(&self, auth: &AuthStore) -> anyhow::Result<()> {
        match self {
            Self::List => {
                for client in auth.list_clients().await? {
                    println!(
                        "{}\t{}\t{:?}\tpaired {}",
                        client.client_id, client.label, client.roles, client.paired_at
                    );
                }
            }
            Self::Revoke { client_id } => {
                let client_id = ClientId::from(client_id.trim());
                auth.revoke_client(&client_id).await?;
                println!("revoked {client_id}");
            }
        }
        Ok(())
    }
}

/// What to do with conversation history.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum HistoryAction {
    /// Physically erase every conversation while keeping settings and usage.
    Erase,
}

impl HistoryAction {
    /// Physically erases every conversation and reports what is left.
    async fn run(&self, store: &CoreStore) -> anyhow::Result<()> {
        match self {
            Self::Erase => {
                store.erase_conversation_history(None).await?;
                tracing::info!("every conversation is erased; settings and usage are kept");
            }
        }
        Ok(())
    }
}
