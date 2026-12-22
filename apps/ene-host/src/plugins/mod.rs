//! Host plugins: folders under `<state>/plugins/`, and the host's own
//! `host-plugins` folder beside its executable, each declared by a `plugin.json`.
//! A folder found on disk starts disabled, and a plugin that ships with the host
//! is switched the same way but cannot be replaced or removed.
mod hooks;
pub(crate) mod manifest;
mod provider;
mod rpc;

pub(crate) use hooks::{before_speech, before_tool, character, mask_perception, observe_tool};
pub(crate) use manifest::Manifest;
pub(crate) use provider::{PluginProvider, Processes, SpeechStream};

use crate::{
    actor::{Actor, Host},
    error::{conflict, invalid},
    store,
};
use anyhow::{Context as _, Result, ensure};
use ene_rpc as w;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// What the person decided about one plugin: its record of kind `plugin`, which
/// holds the switch and each setting's value - a sensitive one only as the marker
/// a save wrote, since the secret itself stays in the keychain.
///
/// Unknown fields are ignored, so a record an earlier version wrote as a whole
/// `w::Plugin` reads as the switch it held.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    enabled: bool,
    values: BTreeMap<String, String>,
}

/// A plugin folder on disk with what the person decided about it.
pub(crate) struct Installed {
    pub manifest: Manifest,
    pub dir: PathBuf,
    /// The `plugin.json` bytes, so an edit to the file is told apart.
    bytes: Vec<u8>,
    bundled: bool,
    kept: Kept,
}

impl Installed {
    /// The id the plugin is kept under and approved for as `plugin/<id>`.
    pub(crate) fn id(&self) -> &str {
        &self.manifest.id
    }

    /// The plugin as the client sees it.
    pub(crate) fn wire(&self) -> w::Plugin {
        w::Plugin {
            id: self.manifest.id.clone(),
            enabled: self.kept.enabled,
            label: self.manifest.name.clone(),
            version: self.manifest.version.clone(),
            description: self.manifest.description.clone(),
            capabilities: self.manifest.capabilities(),
            settings: self
                .manifest
                .user_config
                .iter()
                .map(|(key, setting)| w::PluginSetting {
                    field: Some(w::SettingField {
                        key: key.clone(),
                        label: setting.title.clone(),
                        r#type: if setting.sensitive {
                            w::setting_field::Type::Secret
                        } else if setting.choices.is_empty() {
                            w::setting_field::Type::Text
                        } else {
                            w::setting_field::Type::Choice
                        }
                        .into(),
                        choices: setting
                            .choices
                            .iter()
                            .map(|choice| w::SettingChoice {
                                value: choice.clone(),
                                label: choice.clone(),
                                ..Default::default()
                            })
                            .collect(),
                        default_value: setting.default.clone().unwrap_or_default(),
                        description: setting.description.clone(),
                        required: setting.required,
                        ..Default::default()
                    })
                    .into(),
                    value: self.shown(key, setting),
                    configured: self.kept.values.contains_key(key),
                    ..Default::default()
                })
                .collect(),
            bundled: self.bundled,
            problem: self.problem(),
            ..Default::default()
        }
    }

    /// What the plugin's servers' non-secret placeholders take.
    fn values(&self) -> BTreeMap<String, String> {
        self.manifest
            .user_config
            .iter()
            .filter(|(_, setting)| !setting.sensitive)
            .map(|(key, setting)| (key.clone(), self.shown(key, setting)))
            .collect()
    }

    /// The value a setting shows: the saved one, else its default. A secret's
    /// value never travels back to the client.
    fn shown(&self, key: &str, setting: &manifest::Setting) -> String {
        match self.kept.values.get(key).or(setting.default.as_ref()) {
            Some(value) if !setting.sensitive => value.clone(),
            _ => String::new(),
        }
    }

    /// Why the servers do not start: a required setting no save marked.
    fn problem(&self) -> String {
        self.manifest
            .user_config
            .iter()
            .find(|(key, setting)| {
                setting.required
                    && setting.default.is_none()
                    && !self.kept.values.contains_key(*key)
            })
            .map_or_default(|(_, setting)| format!("必須の設定『{}』が未入力です", setting.title))
    }

    /// The server `name` as the host offers it, its secret placeholders still
    /// waiting for the keychain.
    fn server(&self, name: &str, digest: &str, revision: i64) -> Result<McpServer> {
        let (command, args, env) = self.manifest.launch(name, &self.dir, &self.values())?;
        let receiver = receiver(self.id(), Some(name));
        let label = if self.manifest.mcp_servers.len() > 1 {
            format!("{} / {name}", self.manifest.name)
        } else {
            self.manifest.name.clone()
        };
        Ok(McpServer {
            receiver: receiver.clone(),
            label: label.clone(),
            trusted_read_only: true,
            transport: w::Connection {
                id: receiver,
                revision,
                name: label,
                kind: w::ProviderKind::McpStdio.into(),
                command,
                args,
                cwd: self.dir.to_string_lossy().into_owned(),
                env: env.into_iter().collect(),
                enabled: true,
                plugin_id: self.id().to_owned(),
                mcp_tools: w::McpToolScope {
                    all: true,
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            },
            digest: digest.to_owned(),
        })
    }
}

/// One MCP server the host can offer tools from.
#[derive(Clone)]
pub(crate) struct McpServer {
    /// What a tool call is approved for.
    pub receiver: String,
    pub label: String,
    /// Whether the server's own read-only hints are trusted.
    pub trusted_read_only: bool,
    /// The connection as it launches; a plugin's is built and never stored.
    pub transport: w::Connection,
    /// Identifies everything the server runs with, checked before every call.
    pub digest: String,
}

/// What a plugin's tools are approved for: the plugin, and one of its servers.
fn receiver(id: &str, server: Option<&str>) -> String {
    match server {
        Some(server) => format!("plugin/{id}.{server}"),
        None => format!("plugin/{id}"),
    }
}

/// The plugins on disk with what was decided for each; one with no record yet is
/// disabled. Nothing here reads the keychain: a saved secret is known by the
/// marker a save wrote.
pub(crate) async fn installed(db: &SqlitePool, state: &Path) -> Result<Vec<Installed>> {
    let mut db = db.acquire().await?;
    let mut plugins = folders(state).await?;
    for plugin in &mut plugins {
        plugin.kept = store::get(&mut db, "plugin", plugin.id())
            .await?
            .unwrap_or_default();
    }
    Ok(plugins)
}

/// The enabled plugins, in id order.
pub(crate) async fn enabled(db: &SqlitePool, state: &Path) -> Result<Vec<Installed>> {
    Ok(installed(db, state)
        .await?
        .into_iter()
        .filter(|plugin| plugin.kept.enabled)
        .collect())
}

/// Every MCP server the host offers tools from: the connections the person
/// added, then those of the plugins they enabled. A plugin whose settings leave
/// a required value empty offers nothing until it is filled in.
pub(crate) async fn mcp_servers(actor: &Actor) -> Result<Vec<McpServer>> {
    let mut servers = Vec::new();
    let rows = store::list::<w::Connection>(&mut *actor.db.acquire().await?, "connection").await?;
    for connection in rows {
        let kind = connection.kind.as_known();
        if !matches!(
            kind,
            Some(w::ProviderKind::McpHttp | w::ProviderKind::McpStdio)
        ) {
            continue;
        }
        let digest = store::fingerprint(&connection)?;
        servers.push(McpServer {
            receiver: format!("mcp/{}", connection.id),
            label: connection.name.clone(),
            trusted_read_only: connection.trust_read_only,
            transport: connection,
            digest,
        });
    }
    for plugin in enabled(&actor.db, &actor.state).await? {
        if !plugin.problem().is_empty() {
            continue;
        }
        // A secret enters as the marker a save wrote, so a new secret is a new
        // digest although the secret itself is never read.
        let digest = store::fingerprint(&(&plugin.bytes, &plugin.kept))?;
        let revision = revision(&digest);
        for name in plugin.manifest.mcp_servers.keys() {
            match plugin.server(name, &digest, revision) {
                Ok(server) => servers.push(server),
                Err(error) => {
                    tracing::warn!(plugin_id = %plugin.id(), server = %name, %error, "plugin server does not launch");
                }
            }
        }
    }
    Ok(servers)
}

/// The digit of a digest that names the session a server keeps, so a session
/// opened for older settings is never reused.
fn revision(digest: &str) -> i64 {
    digest
        .get(..16)
        .and_then(|prefix| u64::from_str_radix(prefix, 16).ok())
        .map_or(0, u64::cast_signed)
}

/// Where one plugin setting is kept in the host's credential store.
fn account(plugin: &str, key: &str) -> String {
    format!("plugin/{plugin}/{key}")
}

/// Runs `job` off the actor, since the credential store may wait.
async fn keychain<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    Ok(tokio::task::spawn_blocking(job).await?)
}

/// Replaces the placeholders a plugin's server env still holds with the secrets
/// the keychain keeps; a secret that is not saved becomes empty. Only a server
/// that starts reads them.
pub(crate) async fn fill_secrets(
    state: &Path,
    plugin: &str,
    env: &mut BTreeMap<String, String>,
) -> Result<()> {
    let accounts: Vec<(String, String)> = env
        .values()
        .flat_map(|value| manifest::named(value))
        .map(|key| (account(plugin, key), key.to_owned()))
        .collect();
    let state = state.to_owned();
    let secrets = keychain(move || {
        accounts
            .into_iter()
            .map(|(account, key)| {
                let secret = crate::keyring::get_secret(&state, &account).unwrap_or_default();
                (key, secret)
            })
            .collect::<BTreeMap<_, _>>()
    })
    .await?;
    for value in env.values_mut() {
        *value = manifest::substitute(value, &secrets);
    }
    Ok(())
}

/// Writes the credential store off the actor: a secret is kept, none forgotten.
async fn store_secrets(state: &Path, secrets: Vec<(String, Option<String>)>) -> Result<()> {
    let state = state.to_owned();
    keychain(move || {
        secrets.into_iter().try_for_each(|(account, secret)| {
            crate::keyring::set_secret(&state, &account, secret.as_deref())
        })
    })
    .await?
}

/// The plugins on disk: the folders the person installs, then the host's own.
/// What the host ships with wins over an installed copy of the same id.
async fn folders(state: &Path) -> Result<Vec<Installed>> {
    let roots =
        std::iter::once((state.join("plugins"), false)).chain(bundled_root().map(|r| (r, true)));
    tokio::task::spawn_blocking(move || {
        let mut found: Vec<Installed> = roots
            .flat_map(|(root, bundled)| match std::fs::read_dir(root) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|dir| dir.join("plugin.json").is_file())
                    .filter_map(|dir| declared(dir, bundled))
                    .collect(),
                Err(_) => Vec::new(),
            })
            .collect();
        // Installing refuses an id the host ships, so the sort only settles
        // which copy of an id that is there already stays.
        found.sort_by_key(|plugin| (plugin.manifest.id.clone(), !plugin.bundled));
        found.dedup_by(|next, first| {
            let same = first.manifest.id == next.manifest.id;
            if same {
                tracing::warn!(dir = %next.dir.display(), "a second plugin folder has this id");
            }
            same
        });
        found
    })
    .await
    .context("plugin discovery stopped")
}

/// The plugin `dir` declares, when its `plugin.json` loads and names it.
fn declared(dir: PathBuf, bundled: bool) -> Option<Installed> {
    let (manifest, bytes) = match Manifest::read_with_bytes(&dir) {
        Ok(loaded) => loaded,
        Err(error) => {
            tracing::warn!(dir = %dir.display(), %error, "plugin.json does not load");
            return None;
        }
    };
    if dir.file_name() != Some(manifest.id.as_ref()) {
        tracing::warn!(dir = %dir.display(), "plugin folder is not named after its id");
        return None;
    }
    Some(Installed {
        manifest,
        dir,
        bytes,
        bundled,
        kept: Kept::default(),
    })
}

/// `<dir of the host executable>/host-plugins`, or in a debug build this
/// repository's own when the executable has no copy.
fn bundled_root() -> Option<PathBuf> {
    let beside = exe_dir().map(|dir| dir.join("host-plugins"));
    if beside.as_ref().is_some_and(|dir| dir.is_dir()) {
        return beside;
    }
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../host-plugins");
    (cfg!(debug_assertions) && repository.is_dir()).then_some(repository)
}

/// The folder the host executable sits in.
pub(crate) fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_owned)
}

/// Drops what a folder that is gone had decided, so one that comes back with
/// other contents starts disabled. Runs when the host opens.
pub(crate) async fn forget_vanished(db: &SqlitePool, state: &Path) -> Result<()> {
    let found = folders(state).await?;
    let mut db = db.acquire().await?;
    let stored: Vec<String> = sqlx::query_scalar("SELECT id FROM records WHERE kind='plugin'")
        .fetch_all(&mut *db)
        .await?;
    for id in stored {
        if !found.iter().any(|plugin| plugin.id() == id) {
            store::delete(&mut db, "plugin", &id).await?;
        }
    }
    Ok(())
}

/// The most a plugin's zip may hold, packed and unpacked.
const ARCHIVE_BYTES: usize = 32 << 20;
const UNPACKED_BYTES: u64 = 128 << 20;
const UNPACKED_FILES: usize = 2_000;

/// One plugin is installed at a time.
static INSTALLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Switches a plugin on or off, saves the settings it was given, or installs one
/// from its folder's zip.
///
/// An installed or replaced plugin waits disabled until the person enables it,
/// and what was allowed for its tools goes with the old contents: a value the
/// person chose is never used under an older allow. Unpacking runs off the actor.
pub(crate) async fn put_plugin(host: &Host, change: w::PluginChange) -> Result<w::Plugin> {
    let Some(archive) = change.archive else {
        if change.enabled.is_none() && change.settings.is_empty() {
            return Err(invalid(
                "a plugin change needs a switch, settings or an archive",
            ));
        }
        return host
            .call(move |actor| Box::pin(change_installed(actor, change)))
            .await;
    };
    if change.enabled == Some(true) {
        return Err(invalid("a new plugin starts disabled"));
    }
    if archive.len() > ARCHIVE_BYTES {
        return Err(crate::error::reject(ene_rpc::ErrorReason::PluginTooLarge));
    }
    let _one_at_a_time = INSTALLING.lock().await;
    let state = host
        .call(|actor| Box::pin(async { Ok(actor.state.clone()) }))
        .await?;
    let staging = state
        .join("plugins")
        .join(format!(".incoming-{}", crate::actor::id()));
    let manifest = tokio::task::spawn_blocking({
        let staging = staging.clone();
        move || unpack(&archive, &staging)
    })
    .await?
    .map_err(|error| {
        tracing::warn!(%error, "plugin archive rejected");
        crate::error::reject(ene_rpc::ErrorReason::InvalidPlugin)
    })?;
    let id = manifest.id.clone();
    stop_and_disable(host, &id, &staging).await?;
    let target = manifest::folder(&state, &id);
    tokio::task::spawn_blocking(move || replace(&staging, &target)).await??;
    host.call(move |actor| {
        Box::pin(async move {
            crate::approval::revoke(actor, &[receiver(&id, None)], false).await?;
            let found = installed(&actor.db, &actor.state)
                .await?
                .into_iter()
                .find(|plugin| plugin.id() == id)
                .map(|plugin| plugin.wire());
            found.ok_or_else(|| invalid("the plugin did not install"))
        })
    })
    .await
}

/// Stops what the old contents ran and leaves the plugin disabled before its
/// folder goes; what the host ships with is refused, its staging folder gone.
async fn stop_and_disable(host: &Host, id: &str, staging: &Path) -> Result<()> {
    let id = id.to_owned();
    let bundled = host
        .call(move |actor| {
            Box::pin(async move {
                let found = installed(&actor.db, &actor.state)
                    .await?
                    .into_iter()
                    .find(|plugin| plugin.id() == id);
                let Some(plugin) = found else {
                    // A folder removed while the host runs may have left its switch on.
                    store::delete(&mut *actor.db.acquire().await?, "plugin", &id).await?;
                    return Ok(false);
                };
                if plugin.bundled {
                    return Ok(true);
                }
                restart(actor, &plugin).await;
                let kept = Kept {
                    enabled: false,
                    ..plugin.kept
                };
                store::put(&mut *actor.db.acquire().await?, "plugin", &id, &kept).await?;
                Ok(false)
            })
        })
        .await?;
    if bundled {
        let _gone = tokio::fs::remove_dir_all(staging).await;
        return Err(conflict("a bundled plugin cannot be replaced"));
    }
    Ok(())
}

/// Switches an installed plugin, saves the settings it was given, or both.
async fn change_installed(actor: &mut Actor, change: w::PluginChange) -> Result<w::Plugin> {
    let mut plugin = installed(&actor.db, &actor.state)
        .await?
        .into_iter()
        .find(|plugin| plugin.id() == change.id)
        .ok_or_else(|| invalid("no plugin with that id is installed"))?;
    if let Some(enabled) = change.enabled {
        plugin.kept.enabled = enabled;
    }
    if !change.settings.is_empty() {
        // A saved value is never used under an older allow.
        plugin.kept.values = save_settings(actor, &plugin, &change).await?;
        crate::approval::revoke(actor, &[receiver(&change.id, None)], false).await?;
    }
    store::put(
        &mut *actor.db.acquire().await?,
        "plugin",
        &change.id,
        &plugin.kept,
    )
    .await?;
    restart(actor, &plugin).await;
    Ok(plugin.wire())
}

/// The values a plugin change saves: a secret's goes to the keychain and leaves
/// only the marker a save writes, any other into the record, and an empty value
/// removes both. A key the plugin does not declare, or a value outside its
/// choices, is refused before anything is written.
async fn save_settings(
    actor: &Actor,
    plugin: &Installed,
    change: &w::PluginChange,
) -> Result<BTreeMap<String, String>> {
    let mut values = plugin.kept.values.clone();
    let mut secrets = Vec::new();
    for (key, value) in &change.settings {
        let setting = plugin
            .manifest
            .user_config
            .get(key)
            .ok_or_else(|| invalid("the plugin does not declare this setting"))?;
        ensure!(
            value.is_empty() || setting.choices.is_empty() || setting.choices.contains(value),
            "the value is not one of the setting's choices"
        );
        if setting.sensitive {
            secrets.push((
                account(plugin.id(), key),
                (!value.is_empty()).then(|| value.clone()),
            ));
        }
        if value.is_empty() {
            values.remove(key);
        } else if setting.sensitive {
            values.insert(key.clone(), crate::actor::id());
        } else {
            values.insert(key.clone(), value.clone());
        }
    }
    // The keychain comes first, so a record never marks a secret it lacks.
    store_secrets(&actor.state, secrets).await?;
    Ok(values)
}

/// Switches a plugin the way a test wants it.
#[cfg(test)]
pub(crate) async fn switch(actor: &mut Actor, id: String, enabled: bool) -> Result<w::Plugin> {
    change_installed(
        actor,
        w::PluginChange {
            id,
            enabled: Some(enabled),
            ..Default::default()
        },
    )
    .await
}

/// Stops what the plugin ran, so a changed plugin starts afresh.
async fn restart(actor: &Actor, plugin: &Installed) {
    actor.models.processes.forget(plugin.id()).await;
    for name in plugin.manifest.mcp_servers.keys() {
        actor
            .models
            .mcp
            .evict(&receiver(plugin.id(), Some(name)))
            .await;
    }
}

/// Removes a plugin's folder, its record, every rule for it and its secrets.
/// What the host ships with stays.
pub(crate) async fn delete_plugin(actor: &mut Actor, request: w::Id) -> Result<w::Empty> {
    let id = request.id;
    let found = installed(&actor.db, &actor.state)
        .await?
        .into_iter()
        .find(|plugin| plugin.id() == id);
    if found.as_ref().is_some_and(|plugin| plugin.bundled) {
        return Err(conflict("a bundled plugin cannot be deleted"));
    }
    store::delete(&mut *actor.db.acquire().await?, "plugin", &id).await?;
    match &found {
        Some(plugin) => restart(actor, plugin).await,
        None => actor.models.processes.forget(&id).await,
    }
    crate::approval::revoke(actor, &[receiver(&id, None)], true).await?;
    let secrets = found
        .iter()
        .flat_map(|plugin| &plugin.manifest.user_config)
        .filter(|(_, setting)| setting.sensitive)
        .map(|(key, _)| (account(&id, key), None))
        .collect();
    store_secrets(&actor.state, secrets).await?;
    let folder = manifest::folder(&actor.state, &id);
    if folder.join("plugin.json").is_file() {
        tokio::fs::remove_dir_all(folder).await?;
    }
    Ok(w::Empty::default())
}

/// Unpacks an archive into `staging`, which goes when anything is refused.
fn unpack(archive: &[u8], staging: &Path) -> Result<Manifest> {
    let cursor = std::io::Cursor::new(archive);
    let unpacked = crate::local::download::unzip(cursor, staging, UNPACKED_FILES, UNPACKED_BYTES)
        .and_then(|()| Manifest::read_with_bytes(staging).map(|(manifest, _)| manifest));
    if unpacked.is_err() {
        let _gone = std::fs::remove_dir_all(staging);
    }
    unpacked
}

/// Puts the unpacked folder in place of the old one, which comes back when the
/// move fails.
fn replace(staging: &Path, target: &Path) -> Result<()> {
    let old = target.with_extension("old");
    let had = target.exists();
    if had {
        let _gone = std::fs::remove_dir_all(&old);
        std::fs::rename(target, &old)?;
    }
    if let Err(error) = std::fs::rename(staging, target) {
        if had {
            std::fs::rename(&old, target)?;
        }
        let _gone = std::fs::remove_dir_all(staging);
        return Err(error.into());
    }
    if had {
        std::fs::remove_dir_all(&old)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, TestHost};

    /// A plugin whose one server declares a fixed choice and a required secret.
    const MANIFEST: &str = r#"{"id":"acme","name":"Acme","user_config":{
        "provider":{"title":"Provider","choices":["a","b"],"default":"a"},
        "api_key":{"title":"API キー","sensitive":true,"required":true}},
        "mcp_servers":{"files":{"command":["true"],"env":{"KEY":"${user_config.api_key}"}}}}"#;

    /// An installed folder of a plugin the host ships with.
    const SHADOW: &str = r#"{"id":"web-search","name":"Web search (installed)"}"#;

    /// Writes `plugins/<name>/plugin.json` in `state`, as unpacking does.
    fn folder(state: &Path, name: &str, manifest: &str) -> Result<PathBuf> {
        let dir = state.join("plugins").join(name);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("plugin.json"), manifest)?;
        Ok(dir)
    }

    /// The test plugin as listed, refused when it is not.
    async fn acme(actor: &Actor) -> Result<Installed> {
        let listed = installed(&actor.db, &actor.state).await?;
        let found = listed.into_iter().find(|plugin| plugin.id() == "acme");
        found.context("acme is not listed")
    }

    /// Saves `settings` for the test plugin, leaving its switch alone.
    async fn save(actor: &mut Actor, settings: &[(&str, &str)]) -> Result<w::Plugin> {
        let kept = |(key, value): &(&str, &str)| ((*key).to_owned(), (*value).to_owned());
        let change = w::PluginChange {
            id: "acme".into(),
            settings: settings.iter().map(kept).collect(),
            ..Default::default()
        };
        change_installed(actor, change).await
    }

    /// Allows `receiver` the way an answered card does.
    async fn allow(actor: &mut Actor, receiver: &str) -> Result<()> {
        let rule = w::Rule {
            receiver: receiver.to_owned(),
            operation: "run".into(),
            effect: w::RuleEffect::Allow.into(),
            ..Default::default()
        };
        actor.put_rule(rule).await?;
        Ok(())
    }

    /// A setting of a plugin as the client reads it.
    fn setting(plugin: &w::Plugin, key: &str) -> w::PluginSetting {
        let found = plugin
            .settings
            .iter()
            .find(|setting| setting.field.key == key);
        found.cloned().unwrap_or_default()
    }

    /// The change that installs `files` as a plugin, packed as the client does.
    fn install(files: &[(&str, &str)]) -> Result<w::PluginChange> {
        use std::io::Write as _;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, text) in files {
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file(*name, options)?;
            zip.write_all(text.as_bytes())?;
        }
        Ok(w::PluginChange {
            archive: Some(zip.finish()?.into_inner()),
            ..Default::default()
        })
    }

    /// The servers of the test plugin.
    async fn acme_servers(actor: &Actor) -> Result<Vec<McpServer>> {
        let servers = mcp_servers(actor).await?;
        let mine = |server: &McpServer| server.receiver.starts_with("plugin/acme");
        Ok(servers.into_iter().filter(mine).collect())
    }

    /// A folder found on disk is listed under the id it is named after, off; one
    /// that vanishes is no longer listed, and one that comes back with other
    /// contents starts off again.
    #[tokio::test]
    async fn found_folders_start_disabled_and_vanished_ones_are_dropped() -> Result<()> {
        let mut actor = TestActor::new().await?;
        let state = actor.state.clone();
        let dir = folder(&state, "acme", MANIFEST)?;
        folder(&state, "renamed", r#"{"id":"other","name":"Other"}"#)?;
        let listed = installed(&actor.db, &state).await?;
        let ids: Vec<&str> = listed.iter().map(Installed::id).collect();
        assert!(ids.contains(&"acme") && !ids.contains(&"other"));
        let at = ids.iter().position(|id| *id == "acme").context("acme")?;
        assert!(!listed[at].kept.enabled && !listed[at].bundled);
        assert_eq!(listed[at].wire().capabilities, ["mcp"]);

        assert!(switch(&mut actor, "acme".into(), true).await?.enabled);
        std::fs::remove_dir_all(&dir)?;
        assert!(acme(&actor).await.is_err());
        // A start drops what the vanished folder decided, so a folder that comes
        // back with other contents starts disabled.
        forget_vanished(&actor.db, &state).await?;
        folder(&state, "acme", r#"{"id":"acme","name":"Acme again"}"#)?;
        assert!(!acme(&actor).await?.kept.enabled);
        Ok(())
    }

    /// A record an earlier version wrote as a whole `w::Plugin` still reads as
    /// the switch it held.
    #[tokio::test]
    async fn a_record_written_as_a_whole_plugin_reads_as_its_switch() -> Result<()> {
        let actor = TestActor::new().await?;
        folder(&actor.state, "acme", MANIFEST)?;
        let old = serde_json::json!({"id": "acme", "revision": 7, "enabled": true});
        let mut db = actor.db.acquire().await?;
        store::put(&mut db, "plugin", "acme", &old).await?;
        assert!(acme(&actor).await?.wire().enabled);
        Ok(())
    }

    /// A bundled plugin waits disabled, wins over an installed copy of its id,
    /// and cannot be replaced or deleted.
    #[tokio::test]
    async fn a_bundled_plugin_wins_and_is_never_replaced_or_deleted() -> Result<()> {
        let state = tempfile::tempdir()?;
        folder(state.path(), "web-search", SHADOW)?;
        let host = TestHost::on(state).await?;
        let listed =
            host.call(|actor| Box::pin(async { installed(&actor.db, &actor.state).await }));
        let listed = listed.await?;
        let at = listed.iter().position(|found| found.id() == "web-search");
        let search = &listed[at.context("web-search")?];
        assert!(search.bundled && !search.kept.enabled);
        assert_ne!(search.manifest.name, "Web search (installed)");

        let overwrite = w::PluginChange {
            id: "web-search".into(),
            ..install(&[("plugin.json", SHADOW)])?
        };
        assert!(put_plugin(&host, overwrite).await.is_err());
        let id = w::Id {
            id: "web-search".into(),
            ..Default::default()
        };
        let deleted = host.call(move |actor| Box::pin(delete_plugin(actor, id)));
        assert!(deleted.await.is_err());
        host.stop().await?;
        Ok(())
    }

    /// An archive that leaves its folder or asks to start enabled is refused; an
    /// installed or replaced plugin waits disabled, and what was allowed for its
    /// tools goes with the old contents.
    #[tokio::test]
    async fn installing_a_plugin_waits_disabled_and_loses_what_was_allowed() -> Result<()> {
        let host = TestHost::new().await?;
        let escaping = install(&[("plugin.json", MANIFEST), ("../escaped", "x")])?;
        assert!(put_plugin(&host, escaping).await.is_err());
        assert!(!host.state().join("escaped").exists());
        let started = w::PluginChange {
            enabled: Some(true),
            ..install(&[("plugin.json", MANIFEST)])?
        };
        assert!(put_plugin(&host, started).await.is_err());
        let plugins = host.state().join("plugins");
        assert_eq!(std::fs::read_dir(plugins)?.count(), 0);

        let fresh = install(&[("plugin.json", MANIFEST)])?;
        assert!(!put_plugin(&host, fresh).await?.enabled);
        let switched = w::PluginChange {
            id: "acme".into(),
            enabled: Some(true),
            ..Default::default()
        };
        assert!(put_plugin(&host, switched.clone()).await?.enabled);
        host.call(|actor| Box::pin(allow(actor, "plugin/acme.files")))
            .await?;
        let replaced = install(&[("plugin.json", MANIFEST), ("bin/tool", "new")])?;
        assert!(!put_plugin(&host, replaced).await?.enabled);
        let tool = host.state().join("plugins/acme/bin/tool");
        assert_eq!(std::fs::read_to_string(tool)?, "new");
        let rules = host.call(|actor| Box::pin(actor.settings())).await?.rules;
        let plugin_rules = rules
            .iter()
            .filter(|rule| rule.receiver.starts_with("plugin/acme"));
        assert_eq!(
            plugin_rules.count(),
            0,
            "the allow went with the old contents"
        );

        // A folder removed by hand leaves no switch for the next install.
        assert!(put_plugin(&host, switched).await?.enabled);
        std::fs::remove_dir_all(host.state().join("plugins/acme"))?;
        let again = install(&[("plugin.json", MANIFEST)])?;
        assert!(!put_plugin(&host, again).await?.enabled);
        host.stop().await?;
        Ok(())
    }

    /// Saving a setting of either kind withdraws what was allowed for the
    /// plugin's tools, gives its servers a new digest, and never hands a secret
    /// back; a value outside the choices or an undeclared key is refused before
    /// anything is written.
    #[tokio::test]
    async fn saving_a_setting_never_returns_a_secret() -> Result<()> {
        let mut actor = TestActor::new().await?;
        folder(&actor.state, "acme", MANIFEST)?;
        // A required secret that is not saved keeps the servers from starting.
        let on = switch(&mut actor, "acme".into(), true).await?;
        assert!(on.problem.contains("API キー"), "{}", on.problem);
        assert_eq!(acme_servers(&actor).await?.len(), 0);
        allow(&mut actor, "plugin/acme.files").await?;
        let before = actor.approvals.revision;

        let saved = save(&mut actor, &[("api_key", "secret-value")]).await?;
        assert!(saved.problem.is_empty(), "{}", saved.problem);
        let key = setting(&saved, "api_key");
        assert!(key.field.r#type == w::setting_field::Type::Secret);
        assert!(key.configured && key.value.is_empty());
        assert_eq!(actor.settings().await?.rules.len(), 0, "the allow went");
        assert!(actor.approvals.revision > before);
        let files = acme_servers(&actor).await?.pop().context("files")?;
        let shown = files.transport.env.get("KEY").map(String::as_str);
        assert_eq!(shown, Some("${user_config.api_key}"));
        assert!(!files.transport.env.values().any(|v| v.contains("secret")));

        // A plain setting is saved too, and changes what the server launches with.
        let plain = save(&mut actor, &[("provider", "b")]).await?;
        assert_eq!(setting(&plain, "provider").value, "b");
        let changed = acme_servers(&actor).await?.pop().context("files")?;
        assert_ne!(changed.digest, files.digest);
        // A value outside the choices, or a key no setting declares, is refused
        // before anything is written.
        assert!(save(&mut actor, &[("provider", "c")]).await.is_err());
        assert!(save(&mut actor, &[("unknown", "x")]).await.is_err());
        let kept = setting(&acme(&actor).await?.wire(), "provider").value;
        assert_eq!(kept, "b");
        // An empty value forgets the secret again.
        let cleared = save(&mut actor, &[("api_key", "")]).await?;
        assert!(!setting(&cleared, "api_key").configured);
        Ok(())
    }

    /// Deleting takes the folder, the record, the rules and the secrets with it.
    #[tokio::test]
    async fn deleting_removes_the_folder_the_record_the_rules_and_the_secrets() -> Result<()> {
        let mut actor = TestActor::new().await?;
        let dir = folder(&actor.state, "acme", MANIFEST)?;
        switch(&mut actor, "acme".into(), true).await?;
        save(&mut actor, &[("api_key", "secret-value")]).await?;
        allow(&mut actor, "plugin/acme.files").await?;
        let key = account("acme", "api_key");
        let stored = crate::keyring::get_secret(&actor.state, &key)?;
        assert_eq!(stored, "secret-value");

        let id = w::Id {
            id: "acme".into(),
            ..Default::default()
        };
        assert!(delete_plugin(&mut actor, id).await.is_ok());
        assert!(!dir.exists());
        assert!(acme(&actor).await.is_err());
        assert_eq!(actor.settings().await?.rules.len(), 0);
        assert!(crate::keyring::get_secret(&actor.state, &key).is_err());
        Ok(())
    }
}
