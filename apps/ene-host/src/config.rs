//! Unified [`AppConfig`] loader combining `AppConfig::default()`,
//! `config.json`, `ENE_*` environment variables, and CLI flags via
//! [`figment`].
//!
//! Precedence (lowest to highest):
//! ```text
//! AppConfig::default() < config.json < ENE_* env < CLI flags
//! ```
//! Transient env/CLI overrides apply to the running host's `effective`
//! [`AppConfig`] and [`HostConfig`], without being baked into the persisted
//! `config.json` when the UI later saves unrelated changes.
//!
//! `config.json` is read exactly once per load: the same bytes back both the
//! persisted [`SettingsStore`] (through their SHA-256) and the merged
//! `figment` layer, so no second read can observe a different file in
//! between.
//!
//! `ENE_*` overrides cover only the bootstrap/operational `server.*` and
//! `host.*` settings; `plugins`, `connections`, and `model_assignments` are
//! configured in `config.json` and are not read from the environment.

use crate::paths::{AssetsDir, HostDirs};
use crate::server::HostConfig;
use anyhow::Context as _;
use ene_store::SettingsStore;
use ene_store::credentials::SecretStore;
use ene_store::settings::{AppConfig, CredentialsMode, LoadedConfigFile, read_config_and_hash};
use figment::providers::{Format as _, Json, Serialized};
use figment::value::{Dict, Map, Tag, Value};
use figment::{Figment, Metadata, Profile, Provider};
use serde::Serialize;
use std::net::SocketAddr;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

/// Production disconnect grace period (`docs/api.md` 3-3).
const PRODUCTION_DISCONNECT_GRACE: Duration = Duration::from_secs(30);

/// CLI flags merged on top of `config.json` and `ENE_*` env as typed
/// overrides: an omitted flag serializes to nothing, so it never shadows a
/// lower layer.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CliOverrides {
    /// Overrides for the `"server"` section.
    pub server: ServerOverrides,
}

/// Optional CLI overrides matching `AppConfig.server`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ServerOverrides {
    /// The address to listen on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind: Option<SocketAddr>,
    /// The state folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    /// The private runtime folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_dir: Option<PathBuf>,
    /// Where API keys live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<CredentialsMode>,
    /// The folder holding bundled assets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assets_dir: Option<PathBuf>,
    /// `Host` authorities trusted besides loopback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    /// Browser origins allowed strict CORS besides loopback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_origins: Option<Vec<String>>,
}

/// Resolves [`AppConfig`] and builds a [`HostConfig`] from:
/// `AppConfig::default() < config.json < ENE_* env < CLI flags`.
pub fn load_from_cli(
    explicit_config: Option<PathBuf>,
    cli_overrides: &CliOverrides,
) -> anyhow::Result<HostConfig> {
    load_with_env(
        explicit_config,
        &EneEnvProvider::from_process(),
        cli_overrides,
    )
}

/// Resolves [`HostDirs`] for headless CLI subcommands (`pairings`, `clients`,
/// `history`) through the same Stage 1 + Stage 2 as [`load_from_cli`], but
/// stops at the directories: no `AssetsDir::discover()`, `SecretStore` or
/// `SettingsStore` is built for a command that only needs the paths.
pub fn load_dirs_for_command(
    explicit_config: Option<PathBuf>,
    cli_overrides: &CliOverrides,
) -> anyhow::Result<HostDirs> {
    let resolved = resolve_layers(
        explicit_config,
        &EneEnvProvider::from_process(),
        cli_overrides,
    )?;
    HostDirs::resolve(
        resolved.effective.server.state_dir.as_deref(),
        resolved.effective.server.runtime_dir.as_deref(),
        Some(&resolved.config_path),
    )
}

/// Loads only the [`SettingsStore`] (`host`, `connections`,
/// `model_assignments`, `plugins`) from `dirs.config` for an embedded or test
/// host, without reading process `ENE_*` environment variables. The
/// transport/bootstrap fields (`bind`, `secrets`, `assets`, `allowed_hosts`,
/// `allowed_origins`, `dirs`) are NOT taken from `config.json`'s `"server"`
/// section here; they come from the caller's [`HostConfig`].
pub fn load_for_embedded(dirs: &HostDirs) -> anyhow::Result<SettingsStore> {
    SettingsStore::open_file(&dirs.config)
        .with_context(|| format!("loading config from {}", dirs.config.display()))
}

/// The outcome of Stage 1 (which `config.json` to read, and its raw bytes)
/// and Stage 2 (the merged effective [`AppConfig`]).
struct ResolvedLayers {
    config_path: PathBuf,
    loaded: LoadedConfigFile,
    effective: AppConfig,
}

/// Stage 1 + Stage 2, parameterised by the environment [`Provider`] so unit
/// tests can verify exact precedence without mutating process env vars.
fn resolve_layers(
    explicit_config: Option<PathBuf>,
    env: &EneEnvProvider,
    cli_overrides: &CliOverrides,
) -> anyhow::Result<ResolvedLayers> {
    // Stage 1: decide which `config.json` file to read. The state directory
    // comes from the CLI flag, then `ENE_STATE_DIR` / `ENE_SERVER__STATE_DIR`,
    // then the platform default — the same sources Stage 2 merges, so both
    // stages agree on where `config.json` lives.
    let config_path = match explicit_config.or_else(|| env.config_path()) {
        Some(path) => path,
        None => {
            let state_dir = cli_overrides
                .server
                .state_dir
                .clone()
                .or_else(|| env.state_dir());
            HostDirs::resolve(state_dir.as_deref(), None, None)?.config
        }
    };

    // Read the persisted `AppConfig`, its raw JSON and its SHA-256 directly
    // from disk (if present) exactly once, so runtime UI writes never bake
    // transient env/CLI overrides into `config.json` and the merged layer
    // below cannot observe a different file than the digest was taken over.
    let loaded = read_config_and_hash(&config_path)
        .with_context(|| format!("loading config from {}", config_path.display()))?;

    // Stage 2: merge Default < config.json < ENE_* env < CLI flags. The
    // already-read raw JSON is merged as a string, never re-read from disk.
    let mut figment = Figment::from(Serialized::defaults(AppConfig::default()));
    if let Some(raw) = loaded.raw_json.as_deref() {
        figment = figment.merge(Json::string(raw));
    }
    let effective: AppConfig = figment
        .merge(env)
        .merge(Serialized::globals(cli_overrides))
        .extract()
        .with_context(|| format!("resolving AppConfig from {}", config_path.display()))?;

    Ok(ResolvedLayers {
        config_path,
        loaded,
        effective,
    })
}

/// Core loader parameterised by an environment [`Provider`] so unit tests can
/// verify exact precedence without mutating process env vars.
fn load_with_env(
    explicit_config: Option<PathBuf>,
    env: &EneEnvProvider,
    cli_overrides: &CliOverrides,
) -> anyhow::Result<HostConfig> {
    let resolved = resolve_layers(explicit_config, env, cli_overrides)?;
    let effective = resolved.effective;
    let host_configured =
        resolved.loaded.host_present || effective.host != AppConfig::default().host;
    let dirs = HostDirs::resolve(
        effective.server.state_dir.as_deref(),
        effective.server.runtime_dir.as_deref(),
        Some(&resolved.config_path),
    )?;
    let bind = effective.server.bind;
    let secrets = match effective.server.credentials {
        CredentialsMode::Keychain => SecretStore::System,
        CredentialsMode::File => SecretStore::file(dirs.credentials_file()),
        CredentialsMode::Memory => SecretStore::memory(),
    };
    let assets = effective
        .server
        .assets_dir
        .clone()
        .map(AssetsDir::new)
        .or_else(AssetsDir::discover);
    let allowed_hosts = effective.server.allowed_hosts.clone();
    let allowed_origins = effective.server.allowed_origins.clone();

    let settings = SettingsStore::from_file_parts(
        resolved.config_path,
        resolved.loaded.config,
        effective,
        resolved.loaded.sha256,
        host_configured,
    );
    // An invalid `host.timezone` — from `config.json` or an `ENE_*`
    // override — fails fast here, before the host starts serving.
    ene_host_kernel::settings::validate_startup(&settings)?;

    Ok(HostConfig {
        bind,
        dirs,
        secrets,
        settings: Some(settings),
        assets,
        allowed_hosts,
        allowed_origins,
        extra_plugins: Vec::new(),
        disconnect_grace: PRODUCTION_DISCONNECT_GRACE,
    })
}

/// A deterministic `ENE_*` environment [`Provider`] shared by production
/// ([`EneEnvProvider::from_process`]) and unit tests
/// ([`EneEnvProvider::from_pairs`]), so both map variables into [`AppConfig`]
/// by exactly the same rules.
#[derive(Clone, Debug)]
struct EneEnvProvider(Vec<(String, String)>);

impl EneEnvProvider {
    /// The process environment.
    fn from_process() -> Self {
        Self(std::env::vars().collect())
    }

    /// An explicit environment, for unit tests that must not mutate the
    /// process env.
    #[cfg(test)]
    fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Self(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        )
    }

    /// Stage 1: the config file override, a non-blank `ENE_CONFIG`
    /// (case-insensitive).
    fn config_path(&self) -> Option<PathBuf> {
        self.non_blank_var("ENE_CONFIG").map(PathBuf::from)
    }

    /// Stage 1: the state directory override — non-blank `ENE_STATE_DIR`
    /// first, falling back to non-blank `ENE_SERVER__STATE_DIR`, so Stage 1
    /// and Stage 2 agree on the sectioned form.
    fn state_dir(&self) -> Option<PathBuf> {
        self.non_blank_var("ENE_STATE_DIR")
            .or_else(|| self.non_blank_var("ENE_SERVER__STATE_DIR"))
            .map(PathBuf::from)
    }

    /// The value of one variable, matched case-insensitively, when non-blank.
    fn non_blank_var(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.trim().is_empty())
    }
}

impl Provider for EneEnvProvider {
    fn metadata(&self) -> Metadata {
        Metadata::named("ENE_* environment")
    }

    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        let mut entries: Vec<(&'static str, String, Value, bool)> = Vec::new();
        for (key, raw) in &self.0 {
            let Some(stripped) = strip_ene_prefix(key) else {
                continue;
            };
            let Some((section, field, shortcut)) = map_env_key(stripped) else {
                continue;
            };
            // Blank path values are ignored so an empty `ENE_STATE_DIR=` (or
            // `ENE_SERVER__STATE_DIR=`) cannot replace a real directory with
            // an empty path, in Stage 1 and Stage 2 alike.
            if is_path_field(section, &field) && raw.trim().is_empty() {
                continue;
            }
            let value = env_value(section, &field, raw);
            entries.push((section, field, value, shortcut));
        }
        // Sectioned forms insert first and shortcut forms second, so a
        // shortcut (e.g. `ENE_STATE_DIR`) wins over the sectioned form
        // (`ENE_SERVER__STATE_DIR`) when both name the same path — matching
        // the Stage 1 priority.
        entries.sort_by_key(|(_, _, _, shortcut)| *shortcut);
        let mut root = Dict::new();
        for (section, field, value, _) in entries {
            let entry = root
                .entry(section.to_owned())
                .or_insert_with(|| Value::Dict(Tag::Default, Dict::new()));
            if let Value::Dict(_, inner) = entry {
                inner.insert(field, value);
            }
        }
        Ok(Map::from([(Profile::Default, root)]))
    }
}

/// The key with its `ENE_` prefix stripped, matched case-insensitively.
fn strip_ene_prefix(key: &str) -> Option<&str> {
    key.get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("ENE_"))
        .map(|_| &key[4..])
}

/// Maps one `ENE_`-stripped variable name onto its `server`/`host` field,
/// plus whether it was a shortcut form. Returns `None` for everything else:
/// `plugins`, `connections`, and `model_assignments` are configured only in
/// `config.json`, and unrelated or bootstrap-only keys (such as `ENE_CONFIG`)
/// are ignored.
fn map_env_key(stripped: &str) -> Option<(&'static str, String, bool)> {
    if let Some([section, field]) = shortcut_path(stripped) {
        return Some((section, field.to_owned(), true));
    }
    let segments: Vec<&str> = stripped.split("__").collect();
    if segments.len() != 2 || segments.iter().any(|seg| seg.is_empty()) {
        return None;
    }
    let section = if segments[0].eq_ignore_ascii_case("server") {
        "server"
    } else if segments[0].eq_ignore_ascii_case("host") {
        "host"
    } else {
        return None;
    };
    Some((section, segments[1].to_ascii_lowercase(), false))
}

/// The shortcut forms (`ENE_BIND`, `ENE_STATE_DIR`, ...), matched
/// case-insensitively on the stripped key.
fn shortcut_path(stripped: &str) -> Option<[&'static str; 2]> {
    match stripped.to_ascii_uppercase().as_str() {
        "BIND" => Some(["server", "bind"]),
        "STATE_DIR" => Some(["server", "state_dir"]),
        "RUNTIME_DIR" => Some(["server", "runtime_dir"]),
        "CREDENTIALS" => Some(["server", "credentials"]),
        "ASSETS" | "ASSETS_DIR" => Some(["server", "assets_dir"]),
        "ALLOWED_HOSTS" => Some(["server", "allowed_hosts"]),
        "ALLOWED_ORIGINS" => Some(["server", "allowed_origins"]),
        _ => None,
    }
}

/// The path fields whose blank env values are ignored in both stages.
fn is_path_field(section: &str, field: &str) -> bool {
    section == "server" && matches!(field, "state_dir" | "runtime_dir" | "assets_dir")
}

/// Converts one raw env value into a figment [`Value`]: `host.lan_direct_enabled`
/// parses case-insensitive `"true"`/`"false"` into a boolean; everything else
/// stays the exact string (no TOML-like guessing on string fields).
fn env_value(section: &str, field: &str, raw: &str) -> Value {
    if section == "host" && field == "lan_direct_enabled" {
        if raw.eq_ignore_ascii_case("true") {
            return Value::from(true);
        }
        if raw.eq_ignore_ascii_case("false") {
            return Value::from(false);
        }
    }
    Value::from(raw.to_owned())
}

#[cfg(test)]
fn write_json(path: &Path, value: &serde_json::Value) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn load_with(
        pairs: &[(&str, &str)],
        config_path: Option<PathBuf>,
        cli_overrides: &CliOverrides,
    ) -> anyhow::Result<HostConfig> {
        load_with_env(
            config_path,
            &EneEnvProvider::from_pairs(pairs),
            cli_overrides,
        )
    }

    fn state_dir_overrides(state_dir: &Path) -> CliOverrides {
        CliOverrides {
            server: ServerOverrides {
                state_dir: Some(state_dir.to_path_buf()),
                ..ServerOverrides::default()
            },
        }
    }

    #[test]
    fn precedence_layers_default_config_json_env_and_cli_in_order() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("config.json");
        write_json(
            &config_path,
            &json!({
                "server": {
                    "bind": "127.0.0.1:7000",
                    "credentials": "file",
                    "allowed_hosts": ["from-file.example.com"],
                    "allowed_origins": ["https://file.example.com"]
                },
                "host": {
                    "timezone": "Europe/London",
                    "lan_direct_enabled": false
                },
                "connections": {
                    "openai": {
                        "adapter": "openai",
                        "label": "OpenAI"
                    }
                },
                "model_assignments": {
                    "language": {
                        "connection_id": "openai",
                        "model_id": "gpt-5"
                    }
                }
            }),
        )?;

        // Default < config.json < ENE_* env < CLI flags.
        let cli = CliOverrides {
            server: ServerOverrides {
                bind: Some("127.0.0.1:9090".parse()?),
                state_dir: Some(dir.path().to_path_buf()),
                ..ServerOverrides::default()
            },
        };
        let config = load_with(
            &[
                ("ENE_BIND", "127.0.0.1:8080"),
                ("ENE_ALLOWED_HOSTS", "env1.example.com,env2.example.com"),
                ("ENE_HOST__TIMEZONE", "Asia/Tokyo"),
                ("ENE_HOST__LAN_DIRECT_ENABLED", "true"),
                ("ENE_UNRELATED_VAR", "ignored"),
            ],
            Some(config_path),
            &cli,
        )?;
        assert_eq!(config.bind, "127.0.0.1:9090".parse()?);
        assert_eq!(
            config.allowed_hosts,
            vec!["env1.example.com", "env2.example.com"]
        );
        assert_eq!(config.allowed_origins, vec!["https://file.example.com"]);
        assert!(matches!(config.secrets, SecretStore::File(_)));

        let store = config.settings.as_ref().context("settings store loaded")?;
        let (host, rev) = store.host_settings();
        assert_eq!(rev, 1);
        assert_eq!(host.timezone.as_deref(), Some("Asia/Tokyo"));
        assert!(host.lan_direct_enabled);
        assert_eq!(store.list_connections().len(), 1);
        assert_eq!(store.list_model_assignments().len(), 1);

        // Persisted snapshot keeps the original file values (no env/CLI leak).
        let persisted = store.persisted_snapshot();
        assert_eq!(persisted.server.bind, "127.0.0.1:7000".parse()?);
        assert_eq!(persisted.host.timezone.as_deref(), Some("Europe/London"));
        Ok(())
    }

    #[test]
    fn explicit_config_file_can_supply_state_dir_and_runtime_dir() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("custom.json");
        let custom_state = dir.path().join("my-state");
        let custom_runtime = dir.path().join("my-runtime");
        write_json(
            &config_path,
            &json!({
                "server": {
                    "state_dir": custom_state,
                    "runtime_dir": custom_runtime
                }
            }),
        )?;

        let config = load_with(&[], Some(config_path.clone()), &CliOverrides::default())?;
        assert_eq!(config.dirs.state, custom_state);
        assert_eq!(config.dirs.runtime, custom_runtime);
        assert_eq!(config.dirs.config, config_path);
        Ok(())
    }

    #[test]
    fn malformed_config_json_fails_fast_at_startup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, "{ not valid json")?;

        let result = load_with(&[], Some(config_path), &state_dir_overrides(dir.path()));
        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn non_server_host_env_vars_are_ignored() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = load_with(
            &[
                ("ENE_PLUGINS__ENE.PERCEPTION__ENABLED", "false"),
                ("ENE_CONNECTIONS__OPENAI__LABEL", "1234"),
                ("ENE_MODEL_ASSIGNMENTS__LANGUAGE__MODEL_ID", "true"),
            ],
            Some(dir.path().join("config.json")),
            &state_dir_overrides(dir.path()),
        )?;
        let store = config.settings.as_ref().context("settings store loaded")?;
        let effective = store.effective_snapshot();
        assert!(
            effective.plugins.is_empty(),
            "no plugin (not even a bogus \"ene\") may be injected from ENE_* variables"
        );
        assert!(
            effective.connections.is_empty(),
            "no connection may be injected from ENE_* variables"
        );
        assert!(
            effective.model_assignments.is_empty(),
            "no model assignment may be injected from ENE_* variables"
        );
        Ok(())
    }

    #[test]
    fn allowed_hosts_env_preserves_ipv6_brackets_verbatim() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let config = load_with(
            &[("ENE_ALLOWED_HOSTS", "[fd7a:115c:a1e0::1]")],
            Some(dir.path().join("config.json")),
            &state_dir_overrides(dir.path()),
        )?;
        assert_eq!(
            config.allowed_hosts,
            vec!["[fd7a:115c:a1e0::1]".to_owned()],
            "the IPv6 brackets must survive verbatim"
        );
        Ok(())
    }

    #[test]
    fn empty_state_dir_env_vars_are_ignored_in_both_stages() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let env = [("ENE_STATE_DIR", ""), ("ENE_SERVER__STATE_DIR", "  ")];

        // Stage 2: blank values are skipped, so no empty state_dir override.
        let config = load_with(
            &env,
            Some(dir.path().join("config.json")),
            &CliOverrides::default(),
        )?;
        let store = config.settings.as_ref().context("settings store loaded")?;
        assert_eq!(store.effective_snapshot().server.state_dir, None);

        // Stage 1: blank values do not locate the config file; the CLI flag
        // does.
        let config = load_with(&env, None, &state_dir_overrides(dir.path()))?;
        assert_eq!(config.dirs.config, dir.path().join("config.json"));
        assert_eq!(config.dirs.state, dir.path().to_path_buf());
        Ok(())
    }

    #[test]
    fn sectioned_state_dir_env_locates_the_config_file_in_stage_1() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let state_dir = dir.path().join("state");
        let config_path = state_dir.join("config.json");
        write_json(
            &config_path,
            &json!({"host": {"timezone": "Europe/Berlin"}}),
        )?;
        let state = state_dir.to_str().context("state dir path is UTF-8")?;

        let config = load_with(
            &[("ENE_SERVER__STATE_DIR", state)],
            None,
            &CliOverrides::default(),
        )?;
        assert_eq!(config.dirs.config, config_path);
        assert_eq!(
            config.dirs.state, state_dir,
            "Stage 2 agrees with Stage 1 on ENE_SERVER__STATE_DIR"
        );
        let store = config.settings.as_ref().context("settings store loaded")?;
        assert_eq!(
            store.host_settings().0.timezone.as_deref(),
            Some("Europe/Berlin"),
            "Stage 2 reads the same file Stage 1 located"
        );
        Ok(())
    }

    #[test]
    fn an_invalid_timezone_fails_fast_at_startup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;

        // From config.json.
        let config_path = dir.path().join("config.json");
        write_json(&config_path, &json!({"host": {"timezone": "Mars/Olympus"}}))?;
        let from_file = load_with(&[], Some(config_path), &state_dir_overrides(dir.path()));
        assert!(
            from_file.is_err(),
            "an invalid config.json timezone must fail startup"
        );

        // From an ENE_* override.
        let from_env = load_with(
            &[("ENE_HOST__TIMEZONE", "Mars/Olympus")],
            Some(dir.path().join("missing.json")),
            &state_dir_overrides(dir.path()),
        );
        assert!(
            from_env.is_err(),
            "an invalid ENE_HOST__TIMEZONE must fail startup"
        );
        Ok(())
    }

    #[test]
    fn an_unknown_field_typo_fails_fast_at_startup() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;

        // In config.json.
        let config_path = dir.path().join("config.json");
        write_json(&config_path, &json!({"server": {"port": 8080}}))?;
        let from_file = load_with(&[], Some(config_path), &state_dir_overrides(dir.path()));
        assert!(
            from_file.is_err(),
            "an unknown \"server.port\" field must be rejected"
        );

        // Via an ENE_* variable.
        let from_env = load_with(
            &[("ENE_SERVER__PORT", "8080")],
            Some(dir.path().join("missing.json")),
            &state_dir_overrides(dir.path()),
        );
        assert!(
            from_env.is_err(),
            "ENE_SERVER__PORT must be rejected as an unknown field"
        );
        Ok(())
    }
}
