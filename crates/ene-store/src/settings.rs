//! Unified application configuration (`AppConfig`) backed by `config.json` (or
//! in-memory for tests).
//!
//! `SettingsStore` separates the disk document (`persisted`) from the runtime
//! view (`effective`, resolved by `figment` as
//! `AppConfig::default() < config.json < ENE_* env < CLI flags`). Every UI/API
//! mutation checks its per-entity optimistic `revision`, verifies that
//! `config.json` on disk was not modified externally since the last read or
//! write (via SHA-256), writes atomically via a same-directory temp file, and
//! only then advances the in-memory state.

use crate::db::{Result, StoreError, other};
use crate::records::{RecordReplacement, VersionedRecord};
use ene_domain::id::{CompanionId, ConnectionId, PluginId};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// Per-entity optimistic lock revisions kept in memory for the current host run.
#[derive(Clone, Debug, Default)]
struct Revisions {
    host: u64,
    connections: BTreeMap<ConnectionId, u64>,
    model_assignments: BTreeMap<String, u64>,
    plugins: BTreeMap<PluginId, u64>,
}

impl Revisions {
    /// Initial revisions for a config loaded at startup: present entries start
    /// at `1`, and `host` starts at `1` only when explicitly present in
    /// `config.json` or overridden via env/CLI (otherwise `0`).
    fn from_config(config: &AppConfig, host_configured: bool) -> Self {
        Self {
            host: u64::from(host_configured),
            connections: config
                .connections
                .keys()
                .cloned()
                .map(|id| (id, 1))
                .collect(),
            model_assignments: config
                .model_assignments
                .keys()
                .cloned()
                .map(|key| (key, 1))
                .collect(),
            plugins: config.plugins.keys().cloned().map(|id| (id, 1)).collect(),
        }
    }
}

#[derive(Clone, Debug)]
struct SettingsState {
    /// What sits on disk (never polluted by transient CLI/env overrides).
    persisted: AppConfig,
    /// What the running host reads (initialised from `figment`'s merged layers,
    /// then updated in lockstep with runtime API writes).
    effective: AppConfig,
    revisions: Revisions,
    /// SHA-256 of the bytes last observed on disk (`None` if the file did not exist).
    last_disk_sha256: Option<[u8; 32]>,
}

#[derive(Debug)]
struct SettingsInner {
    path: Option<PathBuf>,
    state: RwLock<SettingsState>,
    write_gate: Mutex<()>,
}

/// Thread-safe handle to [`AppConfig`] (`config.json` or memory).
#[derive(Clone, Debug)]
pub struct SettingsStore {
    inner: Arc<SettingsInner>,
}

impl SettingsStore {
    /// An empty in-memory settings store for unit tests.
    pub fn memory() -> Self {
        Self::memory_with(AppConfig::default(), false)
    }

    /// An in-memory settings store pre-populated with `config`.
    pub fn memory_with(config: AppConfig, host_configured: bool) -> Self {
        let revisions = Revisions::from_config(&config, host_configured);
        Self {
            inner: Arc::new(SettingsInner {
                path: None,
                state: RwLock::new(SettingsState {
                    persisted: config.clone(),
                    effective: config,
                    revisions,
                    last_disk_sha256: None,
                }),
                write_gate: Mutex::new(()),
            }),
        }
    }

    /// Builds a file-backed store from its disk [`AppConfig`], the layered
    /// effective [`AppConfig`] (e.g. from `figment`), the disk file's initial
    /// SHA-256 digest, and whether `"host"` was explicitly configured.
    pub fn from_file_parts(
        path: PathBuf,
        persisted: AppConfig,
        effective: AppConfig,
        initial_sha256: Option<[u8; 32]>,
        host_configured: bool,
    ) -> Self {
        let revisions = Revisions::from_config(&effective, host_configured);
        Self {
            inner: Arc::new(SettingsInner {
                path: Some(path),
                state: RwLock::new(SettingsState {
                    persisted,
                    effective,
                    revisions,
                    last_disk_sha256: initial_sha256,
                }),
                write_gate: Mutex::new(()),
            }),
        }
    }

    /// Opens a file-backed store directly from `path` with no env/CLI overlays.
    /// A missing file starts with defaults without creating anything on disk.
    pub fn open_file(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let loaded = read_config_and_hash(&path)?;
        Ok(Self::from_file_parts(
            path,
            loaded.config.clone(),
            loaded.config,
            loaded.sha256,
            loaded.host_present,
        ))
    }

    /// Path to the backing `config.json`, when file-backed.
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    /// Snapshot of the effective [`AppConfig`].
    pub fn effective_snapshot(&self) -> AppConfig {
        self.inner.state.read().effective.clone()
    }

    /// Snapshot of the persisted [`AppConfig`] (for diagnostics and tests).
    pub fn persisted_snapshot(&self) -> AppConfig {
        self.inner.state.read().persisted.clone()
    }

    /// Current host-wide settings and their revision (`0` when never saved).
    pub fn host_settings(&self) -> (HostSettingsData, u64) {
        let state = self.inner.state.read();
        (state.effective.host.clone(), state.revisions.host)
    }

    /// Updates host-wide settings atomically, checking `expected_revision` and
    /// external disk modifications.
    ///
    /// Each field is written to `persisted` only when it actually changes
    /// against the current `effective` value: a field the UI leaves untouched
    /// may still carry a transient env/CLI override, and baking that override
    /// into `config.json` would make it permanent behind the person's back.
    pub async fn put_host_settings(
        &self,
        expected_revision: u64,
        next: HostSettingsData,
    ) -> Result<u64> {
        self.mutate(move |state| {
            let new_rev = check_revision(state.revisions.host, expected_revision)?;
            if next.timezone != state.effective.host.timezone {
                state.persisted.host.timezone = next.timezone.clone();
            }
            if next.lan_direct_enabled != state.effective.host.lan_direct_enabled {
                state.persisted.host.lan_direct_enabled = next.lan_direct_enabled;
            }
            state.effective.host = next;
            state.revisions.host = new_rev;
            Ok((true, new_rev))
        })
        .await
    }

    /// Every configured provider connection with its revision, in id order.
    pub fn list_connections(&self) -> Vec<VersionedRecord<ConnectionData>> {
        let state = self.inner.state.read();
        state
            .effective
            .connections
            .iter()
            .map(|(id, value)| VersionedRecord {
                id: id.as_str().to_owned(),
                revision: state.revisions.connections.get(id).copied().unwrap_or(1),
                value: value.clone(),
            })
            .collect()
    }

    /// One configured provider connection with its revision, when present.
    pub fn get_connection(&self, id: &ConnectionId) -> Option<VersionedRecord<ConnectionData>> {
        let state = self.inner.state.read();
        let value = state.effective.connections.get(id)?.clone();
        let revision = state.revisions.connections.get(id).copied().unwrap_or(1);
        Some(VersionedRecord {
            id: id.as_str().to_owned(),
            revision,
            value,
        })
    }

    /// Creates or replaces one provider connection.
    pub async fn put_connection(
        &self,
        id: ConnectionId,
        expected_revision: u64,
        value: ConnectionData,
    ) -> Result<u64> {
        self.mutate(move |state| {
            let current = state.revisions.connections.get(&id).copied().unwrap_or(0);
            let new_rev = check_revision(current, expected_revision)?;
            state
                .persisted
                .connections
                .insert(id.clone(), value.clone());
            state.effective.connections.insert(id.clone(), value);
            state.revisions.connections.insert(id, new_rev);
            Ok((true, new_rev))
        })
        .await
    }

    /// Removes one provider connection; removing an absent one is a no-op.
    pub async fn delete_connection(&self, id: ConnectionId) -> Result<()> {
        self.mutate(move |state| {
            let removed_persisted = state.persisted.connections.remove(&id).is_some();
            let removed_effective = state.effective.connections.remove(&id).is_some();
            state.revisions.connections.remove(&id);
            Ok((removed_persisted || removed_effective, ()))
        })
        .await
    }

    /// Every model assignment with its revision, in key order.
    pub fn list_model_assignments(&self) -> Vec<VersionedRecord<ModelAssignmentData>> {
        let state = self.inner.state.read();
        state
            .effective
            .model_assignments
            .iter()
            .map(|(key, value)| VersionedRecord {
                id: key.clone(),
                revision: state
                    .revisions
                    .model_assignments
                    .get(key)
                    .copied()
                    .unwrap_or(1),
                value: value.clone(),
            })
            .collect()
    }

    /// Atomically replaces model assignments, checking every entry's revision
    /// and deleting unnamed keys only when `delete_unnamed` returns `true`.
    pub async fn replace_model_assignments(
        &self,
        entries: Vec<RecordReplacement<ModelAssignmentData>>,
        delete_unnamed: impl Fn(&str, &ModelAssignmentData) -> bool + Send + 'static,
    ) -> Result<()> {
        self.mutate(move |state| {
            let mut next_revisions = state.revisions.model_assignments.clone();
            let mut updates: Vec<(String, u64, ModelAssignmentData)> =
                Vec::with_capacity(entries.len());
            let mut named: BTreeSet<String> = BTreeSet::new();
            for entry in entries {
                let current = state
                    .revisions
                    .model_assignments
                    .get(&entry.id)
                    .copied()
                    .unwrap_or(0);
                let new_rev = check_revision(current, entry.expected_revision)?;
                named.insert(entry.id.clone());
                next_revisions.insert(entry.id.clone(), new_rev);
                updates.push((entry.id, new_rev, entry.value));
            }
            let to_delete: Vec<String> = state
                .effective
                .model_assignments
                .iter()
                .filter(|(key, value)| !named.contains(*key) && delete_unnamed(key, value))
                .map(|(key, _)| key.clone())
                .collect();
            for (key, new_rev, value) in updates {
                // An entry the UI returns unchanged may still carry a
                // transient env override (effective differs from persisted);
                // leave `persisted` untouched for it so the override is not
                // baked into `config.json`. Anything actually changed is
                // persisted.
                let untouched_transient = state.effective.model_assignments.get(&key)
                    == Some(&value)
                    && state.persisted.model_assignments.get(&key) != Some(&value);
                if !untouched_transient {
                    state
                        .persisted
                        .model_assignments
                        .insert(key.clone(), value.clone());
                }
                state.effective.model_assignments.insert(key.clone(), value);
                next_revisions.insert(key, new_rev);
            }
            for key in to_delete {
                state.persisted.model_assignments.remove(&key);
                state.effective.model_assignments.remove(&key);
                next_revisions.remove(&key);
            }
            state.revisions.model_assignments = next_revisions;
            Ok((true, ()))
        })
        .await
    }

    /// Every plugin's saved settings and revision, in plugin id order.
    pub fn list_plugins(&self) -> BTreeMap<PluginId, (PluginSettingsData, u64)> {
        let state = self.inner.state.read();
        state
            .effective
            .plugins
            .iter()
            .map(|(id, value)| {
                let revision = state.revisions.plugins.get(id).copied().unwrap_or(1);
                (id.clone(), (value.clone(), revision))
            })
            .collect()
    }

    /// One plugin's saved settings and revision, when explicitly present.
    pub fn get_plugin(&self, id: &PluginId) -> Option<(PluginSettingsData, u64)> {
        let state = self.inner.state.read();
        let value = state.effective.plugins.get(id)?.clone();
        let revision = state.revisions.plugins.get(id).copied().unwrap_or(1);
        Some((value, revision))
    }

    /// Saves one plugin's settings, checking `expected_revision` and external
    /// disk edits.
    pub async fn put_plugin(
        &self,
        id: PluginId,
        expected_revision: u64,
        value: PluginSettingsData,
    ) -> Result<u64> {
        self.mutate(move |state| {
            let current = state.revisions.plugins.get(&id).copied().unwrap_or(0);
            let new_rev = check_revision(current, expected_revision)?;
            state.persisted.plugins.insert(id.clone(), value.clone());
            state.effective.plugins.insert(id.clone(), value);
            state.revisions.plugins.insert(id, new_rev);
            Ok((true, new_rev))
        })
        .await
    }

    /// Runs a serialized mutation off the async executor: validates against a
    /// cloned candidate state, checks the disk SHA-256, writes atomically when
    /// changed, and commits the new in-memory state only after disk succeeds.
    async fn mutate<T, F>(&self, apply: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut SettingsState) -> Result<(bool, T)> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let _serial = inner.write_gate.lock();
            let mut candidate = inner.state.read().clone();
            let (dirty, answer) = apply(&mut candidate)?;
            if dirty && let Some(path) = inner.path.as_deref() {
                verify_disk_unchanged(path, candidate.last_disk_sha256)?;
                let new_digest = write_config_atomic(path, &candidate.persisted)?;
                candidate.last_disk_sha256 = Some(new_digest);
            }
            if dirty {
                *inner.state.write() = candidate;
            }
            Ok(answer)
        })
        .await
        .map_err(|error| other(anyhow::Error::new(error)))?
    }
}

/// What [`read_config_and_hash`] reads from disk.
#[derive(Clone, Debug)]
pub struct LoadedConfigFile {
    /// Parsed `AppConfig` (defaults for any omitted fields).
    pub config: AppConfig,
    /// SHA-256 of the raw file bytes (`None` if the file did not exist).
    pub sha256: Option<[u8; 32]>,
    /// Whether the JSON file explicitly contained a `"host"` section.
    pub host_present: bool,
    /// The raw JSON text exactly as read from disk (`None` if the file did
    /// not exist), so loaders can re-merge the same bytes without a second
    /// read that could observe a different file.
    pub raw_json: Option<String>,
}

/// Computes the SHA-256 digest of `bytes`.
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Reads and parses `path` together with its raw SHA-256 digest. A missing file
/// yields defaults with `sha256: None`, `host_present: false` and
/// `raw_json: None`.
pub fn read_config_and_hash(path: &Path) -> Result<LoadedConfigFile> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let digest = sha256_bytes(&bytes);
            let raw_json = String::from_utf8(bytes).map_err(|error| {
                other(
                    anyhow::Error::new(error)
                        .context(format!("decoding config file {} as UTF-8", path.display())),
                )
            })?;
            let raw: Value = serde_json::from_str(&raw_json).map_err(|error| {
                other(
                    anyhow::Error::new(error)
                        .context(format!("parsing config file {}", path.display())),
                )
            })?;
            let host_present = raw.as_object().is_some_and(|map| map.contains_key("host"));
            let config: AppConfig = serde_json::from_value(raw).map_err(|error| {
                other(
                    anyhow::Error::new(error)
                        .context(format!("decoding config file {}", path.display())),
                )
            })?;
            Ok(LoadedConfigFile {
                config,
                sha256: Some(digest),
                host_present,
                raw_json: Some(raw_json),
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LoadedConfigFile {
            config: AppConfig::default(),
            sha256: None,
            host_present: false,
            raw_json: None,
        }),
        Err(error) => Err(other(
            anyhow::Error::new(error).context(format!("reading config file {}", path.display())),
        )),
    }
}

/// Verifies that the bytes on disk still match `expected_sha256` before writing.
fn verify_disk_unchanged(path: &Path, expected_sha256: Option<[u8; 32]>) -> Result<()> {
    let actual_sha256 = match std::fs::read(path) {
        Ok(bytes) => Some(sha256_bytes(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(other(
                anyhow::Error::new(error)
                    .context(format!("checking config file {}", path.display())),
            ));
        }
    };
    if actual_sha256 != expected_sha256 {
        return Err(StoreError::ExternalConflict(format!(
            "{} was modified externally; restart ene-host to load the updated config",
            path.display()
        )));
    }
    Ok(())
}

/// Formats `config` as pretty JSON with a trailing newline and replaces `path`
/// atomically via a temp file in the same directory.
fn write_config_atomic(path: &Path, config: &AppConfig) -> Result<[u8; 32]> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| {
        other(anyhow::Error::new(error).context(format!("creating {}", parent.display())))
    })?;
    let mut bytes = serde_json::to_vec_pretty(config)?;
    bytes.push(b'\n');
    let digest = sha256_bytes(&bytes);
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
        other(
            anyhow::Error::new(error)
                .context(format!("creating temp file in {}", parent.display())),
        )
    })?;
    temp.write_all(&bytes).map_err(other)?;
    temp.as_file().sync_all().map_err(other)?;
    temp.persist(path).map_err(|error| {
        other(
            anyhow::Error::new(error.error)
                .context(format!("replacing config file {}", path.display())),
        )
    })?;
    Ok(digest)
}

/// Validates an optimistic lock revision (`0` creates; `> 0` must equal current).
fn check_revision(current: u64, expected: u64) -> Result<u64> {
    if expected == 0 {
        if current == 0 {
            return Ok(1);
        }
        return Err(StoreError::RevisionMismatch {
            expected: 0,
            actual: Some(current),
        });
    }
    if current == expected {
        return Ok(current + 1);
    }
    Err(StoreError::RevisionMismatch {
        expected,
        actual: (current > 0).then_some(current),
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn optimistic_locking_and_atomic_persistence_round_trip() -> Result<()> {
        let dir = tempfile::tempdir().map_err(other)?;
        let path = dir.path().join("config.json");
        let store = SettingsStore::open_file(&path)?;

        assert_eq!(store.host_settings(), (HostSettingsData::default(), 0));
        assert!(!path.exists(), "opening a missing file must not create it");

        let rev1 = store
            .put_host_settings(
                0,
                HostSettingsData {
                    timezone: Some("Asia/Tokyo".to_owned()),
                    lan_direct_enabled: true,
                },
            )
            .await?;
        assert_eq!(rev1, 1);
        assert!(path.exists());

        let mismatch = store
            .put_host_settings(
                0,
                HostSettingsData {
                    timezone: Some("UTC".to_owned()),
                    lan_direct_enabled: false,
                },
            )
            .await;
        assert!(matches!(
            mismatch,
            Err(StoreError::RevisionMismatch {
                expected: 0,
                actual: Some(1)
            })
        ));

        let reopened = SettingsStore::open_file(&path)?;
        assert_eq!(
            reopened.host_settings(),
            (
                HostSettingsData {
                    timezone: Some("Asia/Tokyo".to_owned()),
                    lan_direct_enabled: true,
                },
                1
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn external_manual_edit_is_detected_and_not_clobbered() -> Result<()> {
        let dir = tempfile::tempdir().map_err(other)?;
        let path = dir.path().join("config.json");
        let store = SettingsStore::open_file(&path)?;

        store
            .put_host_settings(
                0,
                HostSettingsData {
                    timezone: Some("Asia/Tokyo".to_owned()),
                    lan_direct_enabled: false,
                },
            )
            .await?;

        // Simulate a person editing `config.json` directly in their editor.
        let manual = "{\n  \"host\": {\n    \"timezone\": \"Europe/Berlin\",\n    \"lan_direct_enabled\": true\n  }\n}\n";
        std::fs::write(&path, manual).map_err(other)?;

        let refused = store
            .put_host_settings(
                1,
                HostSettingsData {
                    timezone: Some("UTC".to_owned()),
                    lan_direct_enabled: false,
                },
            )
            .await;
        assert!(matches!(refused, Err(StoreError::ExternalConflict(_))));
        assert_eq!(
            std::fs::read_to_string(&path).map_err(other)?,
            manual,
            "the manual edit must remain untouched on disk"
        );
        assert_eq!(
            store.host_settings().1,
            1,
            "the in-memory revision must not advance on refused write"
        );
        Ok(())
    }

    #[tokio::test]
    async fn transient_overrides_are_not_baked_into_persisted_file_and_extra_keys_stay()
    -> Result<()> {
        let dir = tempfile::tempdir().map_err(other)?;
        let path = dir.path().join("config.json");
        let initial = json!({
            "$schema": "https://example.invalid/ene-config.schema.json",
            "custom_note": "keep me",
            "server": {
                "bind": "127.0.0.1:8080"
            }
        });
        let raw = serde_json::to_vec_pretty(&initial)?;
        std::fs::write(&path, &raw).map_err(other)?;

        let loaded = read_config_and_hash(&path)?;
        let mut effective = loaded.config.clone();
        // Simulate an ephemeral `ENE_BIND=0.0.0.0:9999` override.
        effective.server.bind = "0.0.0.0:9999".parse().map_err(other)?;

        let store = SettingsStore::from_file_parts(
            path.clone(),
            loaded.config,
            effective,
            loaded.sha256,
            loaded.host_present,
        );
        store
            .put_host_settings(
                0,
                HostSettingsData {
                    timezone: Some("Asia/Tokyo".to_owned()),
                    lan_direct_enabled: false,
                },
            )
            .await?;

        let written: Value =
            serde_json::from_slice(&std::fs::read(&path).map_err(other)?).map_err(other)?;
        assert_eq!(
            written["$schema"],
            json!("https://example.invalid/ene-config.schema.json")
        );
        assert_eq!(written["custom_note"], json!("keep me"));
        assert_eq!(
            written["server"]["bind"],
            json!("127.0.0.1:8080"),
            "transient env/CLI override must not be written into config.json"
        );
        assert_eq!(written["host"]["timezone"], json!("Asia/Tokyo"));
        Ok(())
    }

    #[test]
    fn string_or_vec_accepts_both_comma_strings_and_json_arrays() -> Result<()> {
        let from_csv: ServerConfig = serde_json::from_value(json!({
            "allowed_hosts": "a.example.com, b.example.com , ",
            "allowed_origins": ["https://app.example.com"]
        }))?;
        assert_eq!(
            from_csv.allowed_hosts,
            vec!["a.example.com".to_owned(), "b.example.com".to_owned()]
        );
        assert_eq!(
            from_csv.allowed_origins,
            vec!["https://app.example.com".to_owned()]
        );
        Ok(())
    }

    /// A transient `lan_direct_enabled` override (e.g. from
    /// `ENE_HOST__LAN_DIRECT_ENABLED`) must not be baked into `persisted`
    /// when the UI saves an unrelated `timezone` change, while an explicit
    /// change of `lan_direct_enabled` itself is persisted.
    #[tokio::test]
    async fn put_host_settings_keeps_untouched_transient_fields_out_of_persisted() -> Result<()> {
        let dir = tempfile::tempdir().map_err(other)?;
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            "{\n  \"host\": {\n    \"lan_direct_enabled\": false\n  }\n}\n",
        )
        .map_err(other)?;

        let loaded = read_config_and_hash(&path)?;
        let mut effective = loaded.config.clone();
        // Simulate an ephemeral `ENE_HOST__LAN_DIRECT_ENABLED=true` override.
        effective.host.lan_direct_enabled = true;
        let store = SettingsStore::from_file_parts(
            path.clone(),
            loaded.config,
            effective,
            loaded.sha256,
            loaded.host_present,
        );

        // Save 1 changes only the timezone; the transient `true` must not be
        // written into `persisted`.
        let rev = store
            .put_host_settings(
                1,
                HostSettingsData {
                    timezone: Some("Asia/Tokyo".to_owned()),
                    lan_direct_enabled: true,
                },
            )
            .await?;
        assert_eq!(rev, 2);
        let persisted = store.persisted_snapshot();
        assert_eq!(persisted.host.timezone.as_deref(), Some("Asia/Tokyo"));
        assert!(
            !persisted.host.lan_direct_enabled,
            "the untouched transient override must not be baked into persisted"
        );
        assert!(
            store.host_settings().0.lan_direct_enabled,
            "the effective view still sees the override"
        );

        // Save 2 explicitly changes `lan_direct_enabled` (true -> false):
        // persisted follows the effective value.
        store
            .put_host_settings(
                2,
                HostSettingsData {
                    timezone: Some("Asia/Tokyo".to_owned()),
                    lan_direct_enabled: false,
                },
            )
            .await?;
        assert!(!store.persisted_snapshot().host.lan_direct_enabled);

        // Save 3 explicitly changes it back (false -> true): persisted flips,
        // proving explicit changes are persisted.
        store
            .put_host_settings(
                3,
                HostSettingsData {
                    timezone: Some("Asia/Tokyo".to_owned()),
                    lan_direct_enabled: true,
                },
            )
            .await?;
        assert!(store.persisted_snapshot().host.lan_direct_enabled);

        let written: Value =
            serde_json::from_slice(&std::fs::read(&path).map_err(other)?).map_err(other)?;
        assert_eq!(written["host"]["lan_direct_enabled"], json!(true));
        assert_eq!(written["host"]["timezone"], json!("Asia/Tokyo"));
        Ok(())
    }

    /// Saving one updated model assignment must not bake a second,
    /// untouched assignment that only exists as a transient env override
    /// into `persisted`.
    #[tokio::test]
    async fn replace_model_assignments_keeps_untouched_transient_entries_out_of_persisted()
    -> Result<()> {
        let dir = tempfile::tempdir().map_err(other)?;
        let path = dir.path().join("config.json");
        let initial = json!({
            "model_assignments": {
                "language": { "connection_id": "openai", "model_id": "gpt-4" }
            }
        });
        std::fs::write(&path, serde_json::to_vec_pretty(&initial)?).map_err(other)?;

        let loaded = read_config_and_hash(&path)?;
        let mut effective = loaded.config.clone();
        // Simulate an ephemeral `ENE_MODEL_ASSIGNMENTS__vision__*` override.
        let vision = ModelAssignmentData {
            slot: None,
            companion_id: None,
            connection_id: ConnectionId::from("openai"),
            model_id: "gpt-4-vision".to_owned(),
            settings: Map::new(),
        };
        effective
            .model_assignments
            .insert("vision".to_owned(), vision.clone());
        let store = SettingsStore::from_file_parts(
            path.clone(),
            loaded.config,
            effective,
            loaded.sha256,
            loaded.host_present,
        );

        let updated_language = ModelAssignmentData {
            slot: None,
            companion_id: None,
            connection_id: ConnectionId::from("openai"),
            model_id: "gpt-5".to_owned(),
            settings: Map::new(),
        };
        store
            .replace_model_assignments(
                vec![
                    RecordReplacement {
                        id: "language".to_owned(),
                        expected_revision: 1,
                        value: updated_language,
                    },
                    RecordReplacement {
                        id: "vision".to_owned(),
                        expected_revision: 1,
                        value: vision,
                    },
                ],
                |_, _| false,
            )
            .await?;

        let persisted = store.persisted_snapshot();
        assert_eq!(
            persisted
                .model_assignments
                .get("language")
                .map(|assignment| assignment.model_id.as_str()),
            Some("gpt-5"),
            "the actually changed assignment is persisted"
        );
        assert!(
            !persisted.model_assignments.contains_key("vision"),
            "the untouched transient env override must not be baked into persisted"
        );
        assert_eq!(
            store.effective_snapshot().model_assignments.len(),
            2,
            "the effective view keeps both assignments"
        );

        let written: Value =
            serde_json::from_slice(&std::fs::read(&path).map_err(other)?).map_err(other)?;
        assert_eq!(
            written["model_assignments"]["language"]["model_id"],
            json!("gpt-5")
        );
        assert!(
            written["model_assignments"].get("vision").is_none(),
            "config.json on disk must not gain the transient assignment"
        );
        Ok(())
    }

    /// Typos inside known sections fail fast instead of being silently
    /// dropped, while unknown top-level keys still land in `extra`.
    #[test]
    fn unknown_fields_inside_known_sections_are_rejected() -> Result<()> {
        let dir = tempfile::tempdir().map_err(other)?;
        let path = dir.path().join("config.json");

        for (name, body) in [
            ("server", "{\n  \"server\": {\n    \"port\": 8080\n  }\n}\n"),
            (
                "host",
                "{\n  \"host\": {\n    \"time_zone\": \"UTC\"\n  }\n}\n",
            ),
        ] {
            std::fs::write(&path, body).map_err(other)?;
            assert!(
                read_config_and_hash(&path).is_err(),
                "an unknown field inside \"{name}\" must fail fast"
            );
        }

        let typo: std::result::Result<AppConfig, _> =
            serde_json::from_value(json!({"plugins": {"ene.perception": {"enable": true}}}));
        assert!(
            typo.is_err(),
            "an unknown field inside a plugin entry must be rejected"
        );

        let extra: AppConfig = serde_json::from_value(json!({
            "server": { "bind": "127.0.0.1:0" },
            "custom_note": "keep me"
        }))?;
        assert_eq!(
            extra.extra.get("custom_note"),
            Some(&json!("keep me")),
            "unknown top-level keys still land in `extra`"
        );
        Ok(())
    }
}
