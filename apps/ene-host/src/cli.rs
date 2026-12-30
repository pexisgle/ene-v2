//! The command line: where the host listens and keeps its state, plus the
//! headless management a host without a presence still needs.
//!
//! Every option also reads an `ENE_HOST_*` environment variable, so a systemd
//! unit or a container can configure the host without arguments. The
//! subcommands exist because `docs/api.md` 2-1 lets a person approve a pairing
//! from the command line when no `presence` is connected yet.

use clap::{Parser, Subcommand, ValueEnum};
use ene_domain::id::ClientId;
use ene_host::HostConfig;
use ene_host::auth::AuthStore;
use ene_host::paths::{AssetsDir, HostDirs};
use ene_store::CoreStore;
use ene_store::credentials::SecretStore;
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
    /// The address to listen on.
    #[arg(long, env = "ENE_HOST_BIND", default_value = "127.0.0.1:0")]
    bind: SocketAddr,
    /// The state folder; defaults to this platform's data folder.
    #[arg(long, global = true, env = "ENE_HOST_STATE_DIR")]
    pub(crate) state_dir: Option<PathBuf>,
    /// The private runtime folder; defaults to `<state_dir>/runtime`.
    #[arg(long, global = true, env = "ENE_HOST_RUNTIME_DIR")]
    pub(crate) runtime_dir: Option<PathBuf>,
    /// Where API keys live.
    #[arg(long, env = "ENE_HOST_CREDENTIALS", default_value = "keychain")]
    credentials: CredentialsMode,
    /// The folder holding `assets/characters/*/character.toml`.
    #[arg(long, env = "ENE_HOST_ASSETS")]
    assets_dir: Option<PathBuf>,
    /// Comma-separated `Host` authorities trusted besides loopback.
    #[arg(long, env = "ENE_HOST_ALLOWED_HOSTS", value_delimiter = ',')]
    allowed_hosts: Vec<String>,
    /// Comma-separated browser origins allowed strict CORS.
    #[arg(long, env = "ENE_HOST_ALLOWED_ORIGINS", value_delimiter = ',')]
    allowed_origins: Vec<String>,
    /// Manage pairings, devices or history without a running presence.
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

impl TryFrom<HostArgs> for HostConfig {
    type Error = anyhow::Error;

    fn try_from(args: HostArgs) -> Result<Self, Self::Error> {
        let dirs = HostDirs::resolve(args.state_dir.as_deref(), args.runtime_dir.as_deref())?;
        let assets = args
            .assets_dir
            .map(AssetsDir::new)
            .or_else(AssetsDir::discover);
        let secrets = match args.credentials {
            CredentialsMode::Keychain => SecretStore::System,
            CredentialsMode::File => SecretStore::file(dirs.credentials_file()),
            CredentialsMode::Memory => SecretStore::memory(),
        };
        Ok(Self {
            bind: args.bind,
            dirs,
            secrets,
            assets,
            allowed_hosts: args.allowed_hosts,
            allowed_origins: args.allowed_origins,
            extra_plugins: Vec::new(),
            // A device that drops keeps its companion's place for half a minute, so
            // a short network hiccup does not move the companion away.
            disconnect_grace: std::time::Duration::from_secs(30),
        })
    }
}

/// Where the host keeps API keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CredentialsMode {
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
