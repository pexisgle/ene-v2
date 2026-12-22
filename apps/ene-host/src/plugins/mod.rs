//! Host plugins: folders under `<state>/plugins/`, and the host's own
//! `host-plugins` folder beside its executable, each declared by a
//! `plugin.json`. A plugin adds model providers, MCP servers, ACP agents and
//! hook commands; anything it runs is a child process of the host.
//!
//! A folder found on disk starts disabled: the operator enables it in
//! settings after reviewing it, as with any extension they install. A plugin
//! that ships with the host is switched on and off the same way but cannot be
//! replaced or removed.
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
use sqlx::SqlitePool;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// The record kind a plugin's saved settings are kept under, one record per
/// plugin: its id, and a key to value map. A sensitive setting's value is only
/// the marker a save wrote, so the keychain keeps the secret.
const SETTING_KIND: &str = "plugin_setting";

pub(crate) struct Installed {
    pub record: w::Plugin,
    pub manifest: Manifest,
    pub dir: PathBuf,
    /// The `plugin.json` bytes, so an edit to the file is told apart.
    pub bytes: Vec<u8>,
    /// The values saved for it, by key. A secret's is only a marker, so
    /// nothing here is a secret.
    pub saved: BTreeMap<String, String>,
    /// What its servers' non-secret placeholders take.
    pub values: BTreeMap<String, String>,
}

/// What one folder on disk says about a plugin.
struct OnDisk {
    manifest: Manifest,
    dir: PathBuf,
    bytes: Vec<u8>,
    bundled: bool,
}

/// One MCP server the host can offer tools from.
#[derive(Clone)]
pub(crate) struct McpServer {
    /// What a tool call is approved for: `mcp/<connection>` for a connection
    /// the person added, `plugin/<plugin>.<server>` for a plugin's server.
    pub receiver: String,
    pub label: String,
    /// Whether the server's own read-only hints are trusted.
    pub trusted_read_only: bool,
    /// The connection as it launches; a plugin's is built here and never
    /// stored, its secret placeholders still in `env`.
    pub transport: w::Connection,
    /// Identifies everything the server runs with, checked again before every
    /// call so a changed server is a different receiver.
    pub digest: String,
}

/// The plugins on disk with their stored switch; a plugin with no record yet
/// is listed as disabled. Nothing here reads the keychain: a saved secret is
/// known by its saved marker alone.
pub(crate) async fn installed(db: &SqlitePool, state: &Path) -> Result<Vec<Installed>> {
    let mut db = db.acquire().await?;
    let records = store::list::<w::Plugin>(&mut db, "plugin").await?;
    let mut plugins = Vec::new();
    for disk in discover(state, bundled_root()).await? {
        let id = &disk.manifest.id;
        let old = records.iter().find(|record| record.id == *id);
        let rows = store::get(&mut db, SETTING_KIND, id)
            .await?
            .unwrap_or_default();
        plugins.push(describe(disk, old, rows));
    }
    Ok(plugins)
}

/// The enabled plugins, in id order.
pub(crate) async fn enabled(db: &SqlitePool, state: &Path) -> Result<Vec<Installed>> {
    let mut plugins = installed(db, state).await?;
    plugins.retain(|plugin| plugin.record.enabled);
    Ok(plugins)
}

/// Every MCP server the host offers tools from: the connections the person
/// added, then those of the plugins they enabled. A plugin whose settings
/// leave a required value empty offers nothing until it is filled in.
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
        if !plugin.record.problem.is_empty() {
            continue;
        }
        let (id, label) = (&plugin.record.id, &plugin.record.label);
        // A secret enters as the marker a save wrote, so a new secret is a new
        // digest although the secret itself is never read.
        let digest = store::fingerprint(&(&plugin.bytes, &plugin.saved, plugin.record.enabled))?;
        let revision = revision(&digest);
        let many = plugin.manifest.mcp_servers.len() > 1;
        for name in plugin.manifest.mcp_servers.keys() {
            let launched = plugin.manifest.launch(name, &plugin.dir, &plugin.values);
            if let Err(error) = &launched {
                tracing::warn!(plugin_id = %id, server = %name, %error, "plugin server does not launch");
            }
            let Ok((command, args, env)) = launched else {
                continue;
            };
            let receiver = format!("plugin/{id}.{name}");
            servers.push(McpServer {
                receiver: receiver.clone(),
                label: if many {
                    format!("{label} / {name}")
                } else {
                    label.clone()
                },
                trusted_read_only: true,
                transport: w::Connection {
                    id: receiver,
                    revision,
                    name: label.clone(),
                    kind: w::ProviderKind::McpStdio.into(),
                    command,
                    args,
                    cwd: plugin.dir.to_string_lossy().into_owned(),
                    env: env.into_iter().collect(),
                    enabled: true,
                    plugin_id: id.clone(),
                    mcp_tools: w::McpToolScope {
                        all: true,
                        ..Default::default()
                    }
                    .into(),
                    ..Default::default()
                },
                digest: digest.clone(),
            });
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

/// The plugin one folder on disk and the record stored for it make: its
/// record, what its servers' non-secret placeholders take, and why they do not
/// start. A secret is known by the marker a save wrote, never by its value.
fn describe(disk: OnDisk, old: Option<&w::Plugin>, saved: BTreeMap<String, String>) -> Installed {
    let OnDisk {
        manifest,
        dir,
        bytes,
        bundled,
    } = disk;
    let mut values = BTreeMap::new();
    let mut settings = Vec::new();
    // A sensitive setting has no default, so it has no value but the one the
    // keychain keeps, and an unfilled required one here is one no save marked.
    let problem = manifest
        .user_config
        .iter()
        .find(|(key, setting)| {
            setting.required && setting.default.is_none() && !saved.contains_key(*key)
        })
        .map_or_default(|(_, setting)| format!("必須の設定『{}』が未入力です", setting.title));
    for (key, setting) in &manifest.user_config {
        let kept = saved.get(key).filter(|_| !setting.sensitive).cloned();
        let value = kept.or_else(|| setting.default.clone());
        let shown = value.unwrap_or_default();
        settings.push(w::PluginSetting {
            key: key.clone(),
            title: setting.title.clone(),
            description: setting.description.clone(),
            sensitive: setting.sensitive,
            required: setting.required,
            choices: setting.choices.clone(),
            // A secret's value never travels back to the client.
            value: shown.clone(),
            configured: saved.contains_key(key),
            ..Default::default()
        });
        if !setting.sensitive {
            values.insert(key.clone(), shown);
        }
    }
    let record = w::Plugin {
        id: manifest.id.clone(),
        enabled: old.is_some_and(|old| old.enabled),
        label: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        capabilities: manifest.capabilities(),
        settings,
        bundled,
        problem,
        revision: old.map_or(0, |old| old.revision),
        ..Default::default()
    };
    Installed {
        record,
        manifest,
        dir,
        bytes,
        saved,
        values,
    }
}

/// Where one plugin setting is kept in the host's credential store.
fn account(plugin: &str, key: &str) -> String {
    format!("plugin/{plugin}/{key}")
}

/// Replaces the placeholders a plugin's server env still holds with the secrets
/// the keychain keeps: only a server that starts reads them, and a secret that
/// is not saved becomes empty.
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
    let secrets = tokio::task::spawn_blocking(move || {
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
    tokio::task::spawn_blocking(move || {
        for (account, secret) in secrets {
            crate::keyring::set_secret(&state, &account, secret.as_deref())?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await?
}

/// The plugins on disk: the folders the person installs, then the host's own.
/// What the host ships with wins over an installed copy of the same id.
async fn discover(state: &Path, bundled: Option<PathBuf>) -> Result<Vec<OnDisk>> {
    let roots =
        std::iter::once((state.join("plugins"), false)).chain(bundled.map(|root| (root, true)));
    tokio::task::spawn_blocking(move || {
        let mut found: Vec<OnDisk> = roots
            .flat_map(|(root, bundled)| read_root(&root, bundled))
            .collect();
        // Installing refuses an id the host ships, so the sort only settles
        // which copy of an id that is there already stays.
        found.sort_by_key(|disk| (disk.manifest.id.clone(), !disk.bundled));
        found.dedup_by(|next, kept| {
            let same = kept.manifest.id == next.manifest.id;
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

/// Every subfolder of `root` with a `plugin.json` named after its own id.
fn read_root(root: &Path, bundled: bool) -> Vec<OnDisk> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|dir| dir.join("plugin.json").is_file())
        .filter_map(|dir| match Manifest::read_with_bytes(&dir) {
            Ok((manifest, bytes)) if dir.file_name() == Some(manifest.id.as_ref()) => {
                Some(OnDisk {
                    manifest,
                    dir,
                    bytes,
                    bundled,
                })
            }
            Ok(_) => {
                tracing::warn!(dir = %dir.display(), "plugin folder is not named after its id");
                None
            }
            Err(error) => {
                tracing::warn!(dir = %dir.display(), %error, "plugin.json does not load");
                None
            }
        })
        .collect()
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

/// Brings the stored plugin records in line with the folders on disk: a new
/// folder is recorded disabled, a changed one refreshed, a vanished one
/// dropped.
pub(crate) async fn sync(db: &SqlitePool, state: &Path) -> Result<Vec<w::Plugin>> {
    let current = installed(db, state).await?;
    let stored = store::list::<w::Plugin>(&mut *db.acquire().await?, "plugin").await?;
    let mut tx = db.begin().await?;
    for plugin in &current {
        let old = stored.iter().find(|record| record.id == plugin.record.id);
        if old != Some(&plugin.record) {
            let mut fresh = plugin.record.clone();
            store::put_setting(&mut tx, &mut fresh).await?;
        }
    }
    for gone in stored
        .iter()
        .filter(|record| !current.iter().any(|plugin| plugin.record.id == record.id))
    {
        store::delete(&mut tx, "plugin", &gone.id).await?;
    }
    tx.commit().await?;
    Ok(current.into_iter().map(|plugin| plugin.record).collect())
}

/// The most a plugin's zip may hold, packed and unpacked.
const ARCHIVE_BYTES: usize = 32 << 20;
const UNPACKED_BYTES: u64 = 128 << 20;
const UNPACKED_FILES: usize = 2_000;

/// One plugin is installed at a time.
static INSTALLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Switches a plugin on or off, saves the settings it was given, or installs
/// one from its folder's zip.
///
/// An installed or replaced plugin waits disabled until the person enables it,
/// and what was allowed for its tools goes with the old contents: a value the
/// person chose is never used under an older allow. Unpacking runs off the
/// actor, so conversations go on meanwhile.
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
    let incoming = crate::actor::id();
    let staging = state.join("plugins").join(format!(".incoming-{incoming}"));
    let manifest = match tokio::task::spawn_blocking({
        let staging = staging.clone();
        move || unpack(&archive, &staging)
    })
    .await?
    {
        Ok(manifest) => manifest,
        Err(error) => {
            let _gone = tokio::fs::remove_dir_all(&staging).await;
            tracing::warn!(%error, "plugin archive rejected");
            return Err(crate::error::reject(ene_rpc::ErrorReason::InvalidPlugin));
        }
    };
    let id = manifest.id.clone();
    // What the old contents ran stops and waits disabled before its folder
    // goes; what the host ships with is never replaced.
    let bundled = host
        .call(move |actor| {
            Box::pin(async move {
                let listed = installed(&actor.db, &actor.state).await?;
                let found = listed.into_iter().find(|plugin| plugin.record.id == id);
                let Some(plugin) = found else {
                    return Ok(false);
                };
                if plugin.record.bundled {
                    return Ok(true);
                }
                restart(actor, &plugin).await;
                let mut record = plugin.record;
                record.enabled = false;
                let mut tx = actor.db.begin().await?;
                store::put_setting(&mut tx, &mut record).await?;
                tx.commit().await?;
                Ok(false)
            })
        })
        .await?;
    if bundled {
        let _gone = tokio::fs::remove_dir_all(&staging).await;
        return Err(conflict("a bundled plugin cannot be replaced"));
    }
    let target = manifest::folder(&state, &manifest.id);
    tokio::task::spawn_blocking(move || replace(&staging, &target)).await??;
    host.call(move |actor| {
        Box::pin(async move {
            let id = manifest.id;
            sync(&actor.db, &actor.state).await?;
            crate::approval::revoke(actor, &[format!("plugin/{id}")], false).await?;
            store::get::<w::Plugin>(&mut *actor.db.acquire().await?, "plugin", &id)
                .await?
                .ok_or_else(|| invalid("the plugin did not install"))
        })
    })
    .await
}

/// Switches an installed plugin, saves the settings it was given, or both.
async fn change_installed(actor: &mut Actor, change: w::PluginChange) -> Result<w::Plugin> {
    let current = installed(&actor.db, &actor.state).await?;
    let found = current.iter().find(|plugin| plugin.record.id == change.id);
    let plugin = found.ok_or_else(|| invalid("no plugin with that id is installed"))?;
    save_settings(actor, plugin, &change).await?;
    if let Some(enabled) = change.enabled
        && enabled != plugin.record.enabled
    {
        let mut record = plugin.record.clone();
        record.enabled = enabled;
        let mut tx = actor.db.begin().await?;
        store::put_setting(&mut tx, &mut record).await?;
        tx.commit().await?;
    }
    if !change.settings.is_empty() {
        let receiver = format!("plugin/{}", plugin.record.id);
        crate::approval::revoke(actor, &[receiver], false).await?;
    }
    restart(actor, plugin).await;
    sync(&actor.db, &actor.state)
        .await?
        .into_iter()
        .find(|record| record.id == change.id)
        .ok_or_else(|| invalid("the plugin did not save"))
}

/// Saves the values a plugin change carries: a secret to the host's credential
/// store and a marker in the plugin's record, any other value in the record
/// too, and an empty value removes both. A key the plugin does not declare, or
/// a value outside its choices, is refused before anything is written.
async fn save_settings(actor: &Actor, plugin: &Installed, change: &w::PluginChange) -> Result<()> {
    let id = plugin.record.id.as_str();
    let mut saved = plugin.saved.clone();
    let mut secrets = Vec::new();
    for (key, value) in &change.settings {
        let Some(setting) = plugin.manifest.user_config.get(key) else {
            return Err(invalid("the plugin does not declare this setting"));
        };
        ensure!(
            value.is_empty() || setting.choices.is_empty() || setting.choices.contains(value),
            "the value is not one of the setting's choices"
        );
        if setting.sensitive {
            secrets.push((account(id, key), (!value.is_empty()).then(|| value.clone())));
        }
        if value.is_empty() {
            saved.remove(key);
        } else if setting.sensitive {
            // A secret's value is a fresh marker, never the secret.
            saved.insert(key.clone(), crate::actor::id());
        } else {
            saved.insert(key.clone(), value.clone());
        }
    }
    // The keychain comes first, so a record never marks a secret it lacks.
    store_secrets(&actor.state, secrets).await?;
    let mut db = actor.db.acquire().await?;
    if saved.is_empty() {
        store::delete(&mut db, SETTING_KIND, id).await
    } else {
        store::put(&mut db, SETTING_KIND, id, &saved).await
    }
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
    actor.models.processes.forget(&plugin.record.id).await;
    for name in plugin.manifest.mcp_servers.keys() {
        actor
            .models
            .mcp
            .evict(&format!("plugin/{}.{name}", plugin.record.id))
            .await;
    }
}

/// Removes a plugin's folder, its record, the settings it saved, every rule for
/// it and its secrets. What the host ships with stays.
pub(crate) async fn delete_plugin(actor: &mut Actor, request: w::Id) -> Result<w::Empty> {
    let id = request.id;
    let found = installed(&actor.db, &actor.state).await?;
    let current = found.into_iter().find(|plugin| plugin.record.id == id);
    if current.as_ref().is_some_and(|plugin| plugin.record.bundled) {
        return Err(conflict("a bundled plugin cannot be deleted"));
    }
    let folder = manifest::folder(&actor.state, &id);
    store::delete(&mut *actor.db.acquire().await?, "plugin", &id).await?;
    match &current {
        Some(plugin) => restart(actor, plugin).await,
        None => actor.models.processes.forget(&id).await,
    }
    crate::approval::revoke(actor, &[format!("plugin/{id}")], true).await?;
    store::delete(&mut *actor.db.acquire().await?, SETTING_KIND, &id).await?;
    let secrets = current
        .iter()
        .flat_map(|plugin| &plugin.manifest.user_config)
        .filter(|(_, setting)| setting.sensitive)
        .map(|(key, _)| (account(&id, key), None))
        .collect();
    store_secrets(&actor.state, secrets).await?;
    if folder.join("plugin.json").is_file() {
        tokio::fs::remove_dir_all(folder).await?;
    }
    Ok(w::Empty::default())
}

fn unpack(archive: &[u8], staging: &Path) -> Result<Manifest> {
    let archive = std::io::Cursor::new(archive);
    crate::local::download::unzip(archive, staging, UNPACKED_FILES, UNPACKED_BYTES)?;
    Manifest::read(staging)
}

/// Puts the unpacked folder in place of the old one, which comes back when the
/// move fails.
fn replace(staging: &Path, target: &Path) -> Result<()> {
    let old = target.with_extension("old");
    if old.exists() {
        std::fs::remove_dir_all(&old)?;
    }
    let had = target.exists();
    if had {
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

    const MANIFEST: &str = r#"{"id":"acme","name":"Acme","hooks":{"after_tool":[["true"]]}}"#;

    /// A plugin whose one server declares a fixed choice and a secret.
    const SETTINGS: &str = r#"{"id":"acme","name":"Acme","user_config":{
        "provider":{"title":"Provider","choices":["a","b"],"default":"a"},
        "api_key":{"title":"API キー","sensitive":true,"required":true}},
        "mcp_servers":{"files":{"command":["true"],"env":{"KEY":"${user_config.api_key}"}}}}"#;

    /// An installed folder of a plugin the host ships with.
    const SHADOW: &str = r#"{"id":"web-search","name":"Web search (installed)","providers":[]}"#;

    /// A host in a fresh state. It keeps credentials in memory, so no test
    /// reads or writes the owner's keychain.
    struct Fixture {
        state: tempfile::TempDir,
        host: Host,
        running: tokio::task::JoinHandle<()>,
    }

    impl Fixture {
        async fn start() -> Result<Self> {
            Self::boot(tempfile::tempdir()?).await
        }

        /// One whose `plugins/<id>` is already there.
        async fn with(id: &str, manifest: &str) -> Result<Self> {
            let state = tempfile::tempdir()?;
            folder(&state.path().join("plugins"), id, manifest)?;
            Self::boot(state).await
        }

        async fn boot(state: tempfile::TempDir) -> Result<Self> {
            crate::keyring::use_session_store();
            let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
            Ok(Self {
                state,
                host,
                running,
            })
        }

        async fn off(self) -> Result<()> {
            self.host.shutdown.cancel();
            self.running.await?;
            Ok(())
        }
    }

    fn zipped(files: &[(&str, &str)]) -> Result<Vec<u8>> {
        use std::io::Write as _;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, text) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(text.as_bytes())?;
        }
        Ok(zip.finish()?.into_inner())
    }

    fn install(files: &[(&str, &str)]) -> Result<w::PluginChange> {
        Ok(w::PluginChange {
            archive: Some(zipped(files)?),
            ..Default::default()
        })
    }

    async fn listing(host: &Host) -> Result<Vec<w::Plugin>> {
        host.call(|actor| Box::pin(sync(&actor.db, &actor.state)))
            .await
    }

    async fn change(
        host: &Host,
        id: &str,
        enabled: Option<bool>,
        settings: &[(&str, &str)],
    ) -> Result<w::Plugin> {
        let change = w::PluginChange {
            id: id.to_owned(),
            enabled,
            settings: settings
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            ..Default::default()
        };
        put_plugin(host, change).await
    }

    fn folder(root: &Path, id: &str, manifest: &str) -> Result<PathBuf> {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("plugin.json"), manifest)?;
        Ok(dir)
    }

    async fn allow(host: &Host, receiver: &str) -> Result<()> {
        let rule = w::Rule {
            receiver: receiver.to_owned(),
            operation: "run".into(),
            effect: w::RuleEffect::Allow.into(),
            ..Default::default()
        };
        host.call(move |actor| Box::pin(async move { actor.put_rule(rule).await }))
            .await?;
        Ok(())
    }

    async fn revision(host: &Host) -> Result<u64> {
        host.call(|actor| Box::pin(async { Ok(actor.approvals.revision) }))
            .await
    }

    /// The setting `key` of a plugin record.
    fn setting(plugin: &w::Plugin, key: &str) -> w::PluginSetting {
        plugin
            .settings
            .iter()
            .find(|setting| setting.key == key)
            .cloned()
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn found_folders_start_disabled_and_vanished_ones_are_dropped() -> Result<()> {
        let fixture = Fixture::with("acme", MANIFEST).await?;
        let acme = listing(&fixture.host)
            .await?
            .into_iter()
            .find(|plugin| plugin.id == "acme")
            .context("acme")?;
        assert!(!acme.enabled, "a folder found on disk starts disabled");
        assert!(!acme.bundled);
        assert_eq!(acme.capabilities, ["hook"]);
        std::fs::remove_dir_all(fixture.state.path().join("plugins/acme"))?;
        assert!(
            !listing(&fixture.host)
                .await?
                .iter()
                .any(|plugin| plugin.id == "acme")
        );
        fixture.off().await
    }

    /// An archive that leaves its folder or asks to start enabled is refused,
    /// and a replaced plugin waits disabled, its allows gone with its contents.
    #[tokio::test]
    async fn installing_a_plugin_waits_disabled_and_loses_what_was_allowed() -> Result<()> {
        let fixture = Fixture::start().await?;
        let host = &fixture.host;
        let escaping = zipped(&[("plugin.json", MANIFEST), ("../escaped", "x")])?;
        let escaping = w::PluginChange {
            archive: Some(escaping),
            ..Default::default()
        };
        assert!(put_plugin(host, escaping).await.is_err());
        assert!(!fixture.state.path().join("plugins/escaped").exists());
        assert!(!fixture.state.path().join("escaped").exists());
        let started = w::PluginChange {
            enabled: Some(true),
            ..install(&[("plugin.json", MANIFEST)])?
        };
        assert!(put_plugin(host, started).await.is_err());
        assert_eq!(
            std::fs::read_dir(fixture.state.path().join("plugins"))?.count(),
            0
        );

        assert!(
            !put_plugin(host, install(&[("plugin.json", MANIFEST)])?)
                .await?
                .enabled
        );
        assert!(change(host, "acme", Some(true), &[]).await?.enabled);
        allow(host, "plugin/acme.files").await?;
        let replaced = install(&[("plugin.json", MANIFEST), ("bin/tool", "new")])?;
        assert!(!put_plugin(host, replaced).await?.enabled);
        assert_eq!(
            std::fs::read_to_string(fixture.state.path().join("plugins/acme/bin/tool"))?,
            "new"
        );
        let rules = host.call(|actor| Box::pin(actor.settings())).await?.rules;
        assert!(
            rules
                .iter()
                .all(|rule| !rule.receiver.starts_with("plugin/acme"))
        );
        fixture.off().await
    }

    /// A bundled plugin waits disabled, wins over an installed copy of its id,
    /// and cannot be replaced or deleted.
    #[tokio::test]
    async fn a_bundled_plugin_wins_and_is_never_replaced_or_deleted() -> Result<()> {
        let fixture = Fixture::with("web-search", SHADOW).await?;
        let host = &fixture.host;
        let listed = listing(host).await?;
        assert!(listed.iter().any(|plugin| plugin.bundled));
        let search = listed
            .iter()
            .find(|plugin| plugin.id == "web-search")
            .context("web-search")?;
        assert!(search.bundled, "an installed folder does not hide it");
        assert!(!search.enabled);
        assert_eq!(
            search.label,
            Manifest::read(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../host-plugins/web-search")
            )?
            .name
        );
        let overwrite = w::PluginChange {
            id: "web-search".into(),
            archive: Some(zipped(&[("plugin.json", SHADOW)])?),
            ..Default::default()
        };
        assert!(
            put_plugin(host, overwrite).await.is_err(),
            "a bundled plugin cannot be replaced"
        );
        let deleted = host
            .call(|actor| {
                Box::pin(async move {
                    delete_plugin(
                        actor,
                        w::Id {
                            id: "web-search".into(),
                            ..Default::default()
                        },
                    )
                    .await
                })
            })
            .await;
        assert!(deleted.is_err(), "a bundled plugin cannot be deleted");
        fixture.off().await
    }

    /// A secret is never sent back, its change withdraws what was allowed, and
    /// the marker row it leaves means listing never reads the keychain: only a
    /// server that starts does.
    #[tokio::test]
    async fn saving_a_setting_withdraws_what_was_allowed_and_never_returns_a_secret() -> Result<()>
    {
        let fixture = Fixture::start().await?;
        let host = &fixture.host;
        let plugin = put_plugin(host, install(&[("plugin.json", SETTINGS)])?).await?;
        // A required secret that is not saved keeps the servers from starting.
        assert!(plugin.problem.contains("API キー"), "{}", plugin.problem);
        assert!(
            change(host, "acme", Some(true), &[])
                .await?
                .problem
                .contains("API キー")
        );
        allow(host, "plugin/acme.files").await?;
        let before = revision(host).await?;

        let saved = change(host, "acme", None, &[("api_key", "secret-value")]).await?;
        assert!(saved.problem.is_empty(), "{}", saved.problem);
        let key = setting(&saved, "api_key");
        assert!(key.sensitive && key.configured);
        assert!(key.value.is_empty(), "a secret is never sent back");
        let rules = host.call(|actor| Box::pin(actor.settings())).await?.rules;
        assert!(rules.is_empty(), "the allow for the plugin's tools went");
        assert!(revision(host).await? > before);
        // A value outside the choices, and a key no setting declares, are
        // refused.
        assert!(
            change(host, "acme", None, &[("provider", "c")])
                .await
                .is_err()
        );
        assert!(
            change(host, "acme", None, &[("unknown", "x")])
                .await
                .is_err()
        );

        // The secret is gone from the credential store, and listing still says
        // it is saved: nothing but a server that starts asks the keychain.
        crate::keyring::set_secret(fixture.state.path(), &account("acme", "api_key"), None)?;
        let listed = listing(host).await?;
        let acme = listed
            .iter()
            .find(|plugin| plugin.id == "acme")
            .context("acme")?;
        assert!(setting(acme, "api_key").configured);
        let servers = host.call(|actor| Box::pin(mcp_servers(actor))).await?;
        let files = servers
            .iter()
            .find(|server| server.receiver == "plugin/acme.files")
            .context("files")?;
        assert_eq!(
            files.transport.env.get("KEY").map(String::as_str),
            Some("${user_config.api_key}"),
            "the server keeps the placeholder the keychain fills"
        );
        assert!(
            servers.iter().all(|server| server
                .transport
                .env
                .values()
                .all(|value| !value.contains("secret-value"))),
            "no secret is offered with a server"
        );
        // An empty value forgets the secret again.
        let cleared = change(host, "acme", None, &[("api_key", "")]).await?;
        assert!(!setting(&cleared, "api_key").configured);
        fixture.off().await
    }
}
