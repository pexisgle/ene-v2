//! The command line: optional overrides merged on top of `config.json` and
//! `ENE_*` environment variables via `figment` into `AppConfig`, plus the
//! headless management a host without a presence still needs.
//!
//! [`HostArgs`] is pure `clap` argument parsing; [`HostArgs::to_overrides`]
//! converts the flags into the typed [`CliOverrides`] the config loader
//! merges, so omitted flags never shadow `config.json` or `ENE_*`.

use anyhow::Context as _;
use clap::{Args, Parser, Subcommand, ValueEnum};
use ene_domain::id::ClientId;
use ene_domain::types::ClientRole;
use ene_host::AuthStore;
use ene_host::config::{CliOverrides, ServerOverrides};
use ene_host::paths::HostDirs;
use ene_store::CoreStore;
use ene_store::settings::CredentialsMode;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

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
    /// Manage devices or history without a running presence.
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
    /// Paired devices.
    #[command(subcommand)]
    Clients(ClientAction),
    /// Conversation history.
    #[command(subcommand)]
    History(HistoryAction),
    /// Print the OpenAPI 3.1 document of the `/v1/*` surface.
    Openapi {
        /// Write it here instead of standard output; parent folders are made.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Print the AsyncAPI 3.0 document of the Control WS.
    Asyncapi {
        /// Write it here instead of standard output; parent folders are made.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

impl Command {
    /// Prints or writes the document this command names.
    ///
    /// `None` when this is not one of the two document commands, so the caller
    /// goes on to open the state folder; the documents are a property of the
    /// build, so they are answered with no state folder, database or host.
    pub(crate) fn write_document(&self) -> Option<anyhow::Result<()>> {
        let (document, output) = match self {
            Self::Openapi { output } => (ene_host::server::openapi::openapi_json(), output),
            Self::Asyncapi { output } => (ene_host::server::openapi::asyncapi_json(), output),
            Self::Clients(_) | Self::History(_) => return None,
        };
        Some(document.and_then(|document| write_document(&document, output.as_deref())))
    }

    /// Runs one headless management command.
    pub(crate) async fn run(&self, dirs: &HostDirs) -> anyhow::Result<()> {
        std::fs::create_dir_all(&dirs.state)?;
        let store = CoreStore::open(&dirs.state).await?;
        let auth = AuthStore::new(store.clone(), dirs);
        match self {
            Self::Clients(action) => action.run(&auth).await,
            Self::History(action) => action.run(&store).await,
            // Neither reaches a store: [`Self::write_document`] answered them.
            Self::Openapi { .. } | Self::Asyncapi { .. } => Ok(()),
        }
    }
}

/// Writes one document to `output`, making its parent folders, or prints it.
fn write_document(document: &str, output: Option<&Path>) -> anyhow::Result<()> {
    let Some(path) = output else {
        print!("{document}");
        return Ok(());
    };
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, document).with_context(|| format!("writing {}", path.display()))
}

/// A device role as the CLI names it (CLI `ValueEnum` matching `ClientRole`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum CliClientRole {
    /// The companion conversation surface.
    Presence,
    /// A node that takes tool calls.
    Node,
}

impl From<CliClientRole> for ClientRole {
    fn from(role: CliClientRole) -> Self {
        match role {
            CliClientRole::Presence => ClientRole::Presence,
            CliClientRole::Node => ClientRole::Node,
        }
    }
}

/// What to do with a paired device.
#[derive(Clone, Debug, Subcommand)]
pub(crate) enum ClientAction {
    /// Show every paired device.
    List,
    /// Issue a device token directly, without an invite code: the operator
    /// running this command is the authorization.
    Issue {
        /// The device's `client_id`.
        client_id: String,
        /// The display name; defaults to the `client_id`.
        #[arg(long)]
        label: Option<String>,
        /// The roles the token grants.
        #[arg(long = "role", value_enum, default_values_t = [CliClientRole::Presence])]
        roles: Vec<CliClientRole>,
    },
    /// Revoke one device's token.
    Revoke {
        /// The device's `client_id`.
        client_id: String,
    },
}

impl ClientAction {
    /// Lists, issues or revokes paired devices.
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
            Self::Issue {
                client_id,
                label,
                roles,
            } => {
                let label = label.clone().unwrap_or_else(|| client_id.clone());
                let client_id = ClientId::from(client_id.trim());
                let roles: Vec<ClientRole> = roles.iter().map(|role| (*role).into()).collect();
                let issued = auth.issue_client(&client_id, &label, &roles).await?;
                // The token is shown once, here, so a headless operator can
                // copy it into the device being set up.
                println!("issued {client_id}\t{label}\t{:?}", issued.roles);
                println!("token: {}", issued.token);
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
