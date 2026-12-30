#![forbid(unsafe_code)]

//! The command line: where the host listens and keeps its state, plus the
//! headless management a host without a presence still needs.
//!
//! Every option also reads an `ENE_HOST_*` environment variable, so a systemd
//! unit or a container can configure the host without arguments. The
//! subcommands exist because `docs/api.md` 2-1 lets a person approve a pairing
//! from the command line when no `presence` is connected yet.

use clap::{Parser, Subcommand, ValueEnum};
use ene_domain::id::ClientId;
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
pub struct HostArgs {
    /// The address to listen on.
    #[arg(long, env = "ENE_HOST_BIND", default_value = "127.0.0.1:0")]
    pub bind: String,
    /// The state folder; defaults to this platform's data folder.
    #[arg(long, env = "ENE_HOST_STATE_DIR")]
    pub state_dir: Option<PathBuf>,
    /// The private runtime folder; defaults to `<state_dir>/runtime`.
    #[arg(long, env = "ENE_HOST_RUNTIME_DIR")]
    pub runtime_dir: Option<PathBuf>,
    /// Where API keys live.
    #[arg(long, env = "ENE_HOST_CREDENTIALS", default_value = "keychain")]
    pub credentials: CredentialsMode,
    /// The folder holding `assets/characters/*/character.toml`.
    #[arg(long, env = "ENE_HOST_ASSETS")]
    pub assets_dir: Option<PathBuf>,
    /// Comma-separated `Host` authorities trusted besides loopback.
    #[arg(long, env = "ENE_HOST_ALLOWED_HOSTS", default_value = "")]
    pub allowed_hosts: String,
    /// Comma-separated browser origins allowed strict CORS.
    #[arg(long, env = "ENE_HOST_ALLOWED_ORIGINS", default_value = "")]
    pub allowed_origins: String,
    /// Physically erase every conversation and exit.
    #[arg(long)]
    pub reset_history: bool,
    /// Manage pairings or devices without a running presence.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Where the host keeps API keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CredentialsMode {
    /// The signed-in person's system keychain.
    Keychain,
    /// One owner-only JSON file inside the state folder.
    File,
    /// This process's memory only.
    Memory,
}

/// The headless management commands.
#[derive(Clone, Debug, Subcommand)]
pub enum Command {
    /// Pairing applications.
    Pairings {
        /// What to do with them.
        #[command(subcommand)]
        action: PairingAction,
    },
    /// Paired devices.
    Clients {
        /// What to do with them.
        #[command(subcommand)]
        action: ClientAction,
    },
}

/// What to do with a pairing application.
#[derive(Clone, Debug, Subcommand)]
pub enum PairingAction {
    /// Show every waiting and approved application.
    List,
    /// Approve one by id, as the person would on a presence.
    Approve {
        /// The `pairing_id` the device was given.
        id: String,
    },
}

/// What to do with a paired device.
#[derive(Clone, Debug, Subcommand)]
pub enum ClientAction {
    /// Show every paired device.
    List,
    /// Revoke one device's token.
    Revoke {
        /// The device's `client_id`.
        client_id: String,
    },
}

impl HostArgs {
    /// The state folder this run uses.
    pub fn state_dir(&self) -> anyhow::Result<PathBuf> {
        match &self.state_dir {
            Some(dir) => Ok(dir.clone()),
            None => Ok(default_data_dir()?.join("ene-host")),
        }
    }

    /// The private runtime folder this run uses.
    pub fn runtime_dir(&self, state_dir: &std::path::Path) -> PathBuf {
        self.runtime_dir
            .clone()
            .unwrap_or_else(|| state_dir.join("runtime"))
    }

    /// The secret store the `--credentials` mode names.
    pub fn secrets(&self, state_dir: &std::path::Path) -> SecretStore {
        match self.credentials {
            CredentialsMode::Keychain => SecretStore::System,
            CredentialsMode::File => SecretStore::file(state_dir.join("private/credentials.json")),
            CredentialsMode::Memory => SecretStore::memory(),
        }
    }

    /// The address to bind, parsed.
    pub fn socket_addr(&self) -> anyhow::Result<SocketAddr> {
        self.bind
            .parse()
            .map_err(|error| anyhow::anyhow!("`{}` is not an address: {error}", self.bind))
    }

    /// The characters folder, when this run was told where it is.
    pub fn assets(&self) -> Option<PathBuf> {
        self.assets_dir.clone().or_else(discover_assets)
    }

    /// The device id one management command names.
    pub fn client_id_of(client_id: &str) -> ClientId {
        ClientId::from(client_id.trim())
    }
}

/// A comma-separated list, trimmed and without empty entries.
pub fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// This platform's data folder for applications of this user.
fn default_data_dir() -> anyhow::Result<PathBuf> {
    directories::BaseDirs::new()
        .map(|dirs| dirs.data_dir().to_path_buf())
        .ok_or_else(|| anyhow::anyhow!("this platform has no data folder for the current user"))
}

/// Finds `assets/` next to the executable, in the working directory, or in the
/// repository the binary was built from.
fn discover_assets() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("assets"));
        candidates.push(dir.join("../../../assets"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("assets"));
        candidates.push(cwd.join("../../assets"));
    }
    if let Some(manifest) = option_env!("CARGO_MANIFEST_DIR") {
        candidates.push(PathBuf::from(manifest).join("../../assets"));
    }
    candidates
        .into_iter()
        .find(|candidate| candidate.join("characters").is_dir())
}
