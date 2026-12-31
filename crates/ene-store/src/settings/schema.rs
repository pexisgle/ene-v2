//! The `config.json` schema: the pure configuration data types every layer
//! (disk document, `figment` layers, CLI overrides) shares.

use ene_domain::id::{CompanionId, ConnectionId, PluginId};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;

/// Default listen address: `127.0.0.1:0` (OS-assigned free loopback port).
pub const DEFAULT_BIND: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

/// Where the host keeps API keys and plugin secrets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialsMode {
    /// The signed-in person's system keychain.
    #[default]
    Keychain,
    /// One owner-only JSON file inside the state folder.
    File,
    /// This process's memory only.
    Memory,
}

/// Bootstrap/infrastructure settings under `"server"` in `config.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Address to listen on (`127.0.0.1:0` asks the OS for a free port).
    pub bind: SocketAddr,
    /// Persistent state directory (`ene.sqlite`, blobs, avatars, plugin data).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    /// Owner-only runtime directory (`connection.json`, parked pairing tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_dir: Option<PathBuf>,
    /// Where API keys and plugin secrets live.
    pub credentials: CredentialsMode,
    /// Optional read-only bundled assets folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets_dir: Option<PathBuf>,
    /// `Host` authorities trusted besides loopback.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_string_or_vec"
    )]
    pub allowed_hosts: Vec<String>,
    /// Browser origins allowed strict CORS besides loopback.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_string_or_vec"
    )]
    pub allowed_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND,
            state_dir: None,
            runtime_dir: None,
            credentials: CredentialsMode::default(),
            assets_dir: None,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
        }
    }
}

/// Host-wide operational settings under `"host"` in `config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HostSettingsData {
    /// IANA timezone name (e.g. `Asia/Tokyo`); `None` falls back to the machine timezone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Whether the host listens on the LAN directly (default off).
    #[serde(default)]
    pub lan_direct_enabled: bool,
}

/// One provider connection under `"connections.<id>"` in `config.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionData {
    /// The provider adapter id the owning plugin declares.
    pub adapter: String,
    /// Human-readable display name.
    pub label: String,
    /// Optional custom endpoint or base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Secret-store account name for the API key (never the key itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_slot: Option<String>,
    /// Additional non-secret provider settings.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub settings: Map<String, Value>,
}

/// One model assignment under `"model_assignments.<key>"` in `config.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelAssignmentData {
    /// Explicit slot name when the map key alone would be ambiguous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    /// Optional per-companion override scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    /// Target connection id.
    pub connection_id: ConnectionId,
    /// Provider model identifier.
    pub model_id: String,
    /// Additional per-slot model settings.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub settings: Map<String, Value>,
}

impl ModelAssignmentData {
    /// Resolves `(slot, companion_id)` from explicit fields or the canonical map key
    /// (`"<slot>"` or `"<companion_id>:<slot>"`).
    pub fn resolve_scope(&self, key: &str) -> (String, Option<CompanionId>) {
        if let Some(slot) = &self.slot {
            return (slot.clone(), self.companion_id.clone());
        }
        match key.split_once(':') {
            Some((companion, slot)) if !companion.is_empty() && !slot.is_empty() => {
                (slot.to_owned(), Some(CompanionId::from(companion)))
            }
            _ => (key.to_owned(), self.companion_id.clone()),
        }
    }
}

/// Human-facing settings of one plugin under `"plugins.<id>"` in `config.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginSettingsData {
    /// Whether the person has this plugin turned on (defaults to `true`).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Non-secret plugin settings (secrets are redacted to `null` and stored in `SecretStore`).
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub settings: Map<String, Value>,
    /// Explicit list of approved `head_pinned` tools, when overridden or saved by the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_tools: Option<Vec<String>>,
}

impl Default for PluginSettingsData {
    fn default() -> Self {
        Self {
            enabled: true,
            settings: Map::new(),
            approved_tools: None,
        }
    }
}

const fn default_true() -> bool {
    true
}

/// Unified application configuration for `ene-host`, layered via `figment` as:
/// `AppConfig::default() < config.json < ENE_* env < CLI flags`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Optional JSON Schema reference preserved across rewrites.
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Bootstrap/infrastructure settings.
    pub server: ServerConfig,
    /// Host-wide operational settings.
    pub host: HostSettingsData,
    /// Provider connections keyed by `connection_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub connections: BTreeMap<ConnectionId, ConnectionData>,
    /// Model slot assignments keyed by `<slot>` or `<companion_id>:<slot>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_assignments: BTreeMap<String, ModelAssignmentData>,
    /// Plugin enable switches and settings keyed by `plugin_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<PluginId, PluginSettingsData>,
    /// Unknown top-level keys preserved verbatim when writing back to disk.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Deserializes either a JSON/TOML array of strings (`["a", "b"]`) or a
/// comma-separated string (`"a,b"`) such as `ENE_ALLOWED_HOSTS`.
pub fn deserialize_string_or_vec<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        Vec(Vec<String>),
        String(String),
    }

    match Option::<StringOrVec>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(StringOrVec::Vec(items)) => Ok(items
            .into_iter()
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect()),
        Some(StringOrVec::String(raw)) => Ok(raw
            .split(',')
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect()),
    }
}
