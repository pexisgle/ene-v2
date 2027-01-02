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

mod schema;
mod store;

pub use schema::{
    AppConfig, ConnectionData, CredentialsMode, DEFAULT_BIND, HostSettingsData,
    ModelAssignmentData, PluginSettingsData, ServerConfig, deserialize_string_or_vec,
};
pub use store::{LoadedConfigFile, SettingsStore, read_config_and_hash, sha256_bytes};
