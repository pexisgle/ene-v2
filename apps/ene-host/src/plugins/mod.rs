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
pub(crate) use provider::{PluginProvider, Processes};

use crate::{
    actor::{Actor, Host},
    error::{conflict, invalid},
    store,
};
use anyhow::{Context as _, Result, ensure};
use ene_rpc as w;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlx::SqlitePool;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// The record kind a plugin's non-sensitive setting values are kept under,
/// one `<plugin>/<key>` record each. A sensitive value lives in the host's
/// credential store instead.
const SETTING_KIND: &str = "plugin_setting";

/// A plugin folder as it is on disk.
pub(crate) struct Found {
    pub dir: PathBuf,
    pub manifest: Manifest,
    /// The `plugin.json` bytes, so any edit to the file is told apart.
    pub bytes: Vec<u8>,
    /// Whether the folder ships with the host rather than being installed.
    pub bundled: bool,
}

pub(crate) struct Installed {
    pub record: w::Plugin,
    pub manifest: Manifest,
    pub dir: PathBuf,
    /// The `plugin.json` bytes it was read from.
    pub bytes: Vec<u8>,
    /// What its servers launch with, secrets included. Nothing but a child's
    /// environment ever receives these values.
    pub values: BTreeMap<String, String>,
}

/// One MCP server the host can offer tools from.
#[derive(Clone)]
pub(crate) struct McpServer {
    /// What a tool call is approved for: `mcp/<connection>` for a connection
    /// the person added, `plugin/<plugin>.<server>` for a plugin's server.
    pub receiver: String,
    /// The name the person sees.
    pub label: String,
    /// Whether the server's own read-only hints are trusted.
    pub trusted_read_only: bool,
    /// The connection as it launches. A plugin's is built here and never
    /// stored.
    pub transport: w::Connection,
    /// Identifies everything the server runs with, checked again before every
    /// call so a changed server is a different receiver.
    pub digest: String,
}

/// One saved non-sensitive setting. The record id is `<plugin>/<key>`, which
/// is also what a save and a delete name.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Saved {
    plugin: String,
    key: String,
    value: String,
}

/// A plugin's settings: what its servers launch with, and what the RPC
/// reports. A secret's value is in `values` and never in `fields`.
struct Configured {
    values: BTreeMap<String, String>,
    fields: Vec<w::PluginSetting>,
    /// Why the plugin's servers do not start; empty when nothing stops them.
    problem: String,
}

/// The plugins on disk with their stored switch; a plugin that has no record
/// yet is listed as disabled.
pub(crate) async fn installed(db: &SqlitePool, state: &Path) -> Result<Vec<Installed>> {
    let records = store::list::<w::Plugin>(&mut *db.acquire().await?, "plugin").await?;
    let saved = saved(db).await?;
    let empty = BTreeMap::new();
    let mut plugins = Vec::new();
    for found in discover(state).await? {
        let old = records.iter().find(|record| record.id == found.manifest.id);
        let configured = configured(
            state,
            &found.manifest,
            saved.get(&found.manifest.id).unwrap_or(&empty),
        )
        .await;
        let mut record = record(&found, old.is_some_and(|old| old.enabled), &configured);
        record.revision = old.map_or(0, |old| old.revision);
        plugins.push(Installed {
            record,
            manifest: found.manifest,
            dir: found.dir,
            bytes: found.bytes,
            values: configured.values,
        });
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
    {
        let mut db = actor.db.acquire().await?;
        for connection in store::list::<w::Connection>(&mut db, "connection").await? {
            if !matches!(
                connection.kind.as_known(),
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
    }
    for plugin in enabled(&actor.db, &actor.state).await? {
        if !plugin.record.problem.is_empty() {
            continue;
        }
        let digest = digest(&plugin)?;
        let revision = revision(&digest);
        let many = plugin.manifest.mcp_servers.len() > 1;
        for name in plugin.manifest.mcp_servers.keys() {
            let launch = match plugin.manifest.launch(name, &plugin.dir, &plugin.values) {
                Ok(launch) => launch,
                Err(error) => {
                    tracing::warn!(plugin_id = %plugin.record.id, server = %name, %error, "plugin server does not launch");
                    continue;
                }
            };
            let receiver = format!("plugin/{}.{name}", plugin.record.id);
            servers.push(McpServer {
                receiver: receiver.clone(),
                label: if many {
                    format!("{} / {name}", plugin.record.label)
                } else {
                    plugin.record.label.clone()
                },
                trusted_read_only: true,
                transport: w::Connection {
                    id: receiver,
                    revision,
                    name: plugin.record.label.clone(),
                    kind: w::ProviderKind::McpStdio.into(),
                    command: launch.command,
                    args: launch.args,
                    cwd: plugin.dir.to_string_lossy().into_owned(),
                    env: launch.env.into_iter().collect(),
                    enabled: true,
                    plugin_id: plugin.record.id.clone(),
                    mcp_tools: Some(w::McpToolScope {
                        all: true,
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                },
                digest: digest.clone(),
            });
        }
    }
    Ok(servers)
}

/// The digit of a digest that names the session a server keeps: a revision
/// that changes whenever what the server runs with changes, so a session
/// opened for older settings is never reused.
fn revision(digest: &str) -> i64 {
    digest
        .get(..16)
        .and_then(|prefix| u64::from_str_radix(prefix, 16).ok())
        .map_or(0, u64::cast_signed)
}

/// Identifies a plugin's servers: its `plugin.json`, its settings and whether
/// it is switched on. A secret enters only as a hash of its value.
fn digest(plugin: &Installed) -> Result<String> {
    let mut settings = Vec::new();
    for (key, setting) in &plugin.manifest.user_config {
        let value = plugin.values.get(key);
        let recorded = if setting.sensitive {
            value.map(|value| hex::encode(Sha256::digest(value.as_bytes())))
        } else {
            value.cloned()
        };
        settings.push((key.clone(), recorded));
    }
    store::fingerprint(&(&plugin.bytes, settings, plugin.record.enabled))
}

/// The saved non-sensitive values, by plugin and key.
async fn saved(db: &SqlitePool) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
    let mut values = BTreeMap::<String, BTreeMap<String, String>>::new();
    let rows = store::list::<Saved>(&mut *db.acquire().await?, SETTING_KIND).await?;
    for row in rows {
        values
            .entry(row.plugin)
            .or_default()
            .insert(row.key, row.value);
    }
    Ok(values)
}

/// A plugin's settings as the RPC reports them and as its servers receive
/// them: each key takes its saved value, else its default, else nothing.
async fn configured(
    state: &Path,
    manifest: &Manifest,
    saved: &BTreeMap<String, String>,
) -> Configured {
    let secrets = secrets(state, manifest).await;
    let mut values = BTreeMap::new();
    let mut fields = Vec::new();
    let mut problem = String::new();
    for (key, setting) in &manifest.user_config {
        let stored = if setting.sensitive {
            secrets.get(key).cloned().flatten()
        } else {
            saved.get(key).cloned()
        };
        let configured = stored.is_some();
        let value = stored.or_else(|| setting.default.clone());
        if problem.is_empty() && setting.required && value.is_none() {
            problem = format!("必須の設定『{}』が未入力です", setting.title);
        }
        values.insert(key.clone(), value.clone().unwrap_or_default());
        fields.push(w::PluginSetting {
            key: key.clone(),
            title: setting.title.clone(),
            description: setting.description.clone(),
            sensitive: setting.sensitive,
            required: setting.required,
            choices: setting.choices.clone(),
            // A secret never travels back to the client.
            value: if setting.sensitive {
                String::new()
            } else {
                value.unwrap_or_default()
            },
            configured,
            ..Default::default()
        });
    }
    Configured {
        values,
        fields,
        problem,
    }
}

/// The saved values of a plugin's sensitive settings, by key. The keychain is
/// asked off the actor, and a value that cannot be read counts as unsaved.
async fn secrets(state: &Path, manifest: &Manifest) -> BTreeMap<String, Option<String>> {
    let accounts: Vec<(String, String)> = manifest
        .user_config
        .iter()
        .filter(|(_, setting)| setting.sensitive)
        .map(|(key, _)| (key.clone(), account(&manifest.id, key)))
        .collect();
    if accounts.is_empty() {
        return BTreeMap::new();
    }
    let state = state.to_owned();
    tokio::task::spawn_blocking(move || {
        accounts
            .into_iter()
            .map(|(key, account)| (key, crate::keyring::get_secret(&state, &account).ok()))
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Where one plugin setting is kept in the host's credential store.
fn account(plugin: &str, key: &str) -> String {
    format!("plugin/{plugin}/{key}")
}

/// The plugins on disk, from the folders the person installs and from the
/// host's own `host-plugins` folder.
async fn discover(state: &Path) -> Result<Vec<Found>> {
    discover_in(state, bundled_root()).await
}

/// [`discover`], with the folder the host ships its plugins in given by the
/// caller, so a test can say what the host ships.
async fn discover_in(state: &Path, bundled: Option<PathBuf>) -> Result<Vec<Found>> {
    let roots = roots(state, bundled);
    tokio::task::spawn_blocking(move || {
        let mut found = Vec::new();
        for (root, bundled) in roots {
            found.extend(read_root(&root, bundled));
        }
        // A plugin the host already ships wins over an installed copy of the
        // same id, which installing refuses anyway: the sort puts the bundled
        // copy first, and the first one of an id is the one kept.
        found.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id).then(b.bundled.cmp(&a.bundled)));
        let mut unique: Vec<Found> = Vec::new();
        for plugin in found {
            match unique.last() {
                Some(kept) if kept.manifest.id == plugin.manifest.id => {
                    tracing::warn!(dir = %plugin.dir.display(), "a second plugin folder has this id");
                }
                _ => unique.push(plugin),
            }
        }
        unique.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
        unique
    })
    .await
    .context("plugin discovery stopped")
}

/// One folder of plugin folders: every subfolder with a `plugin.json` that
/// loads and is named after its id.
fn read_root(root: &Path, bundled: bool) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|dir| dir.join("plugin.json").is_file())
        .filter_map(|dir| match Manifest::read_with_bytes(&dir) {
            Ok((manifest, bytes)) if dir.file_name() == Some(manifest.id.as_ref()) => Some(Found {
                dir,
                manifest,
                bytes,
                bundled,
            }),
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

/// The folders plugins are read from: the ones the person installs, then the
/// host's own.
fn roots(state: &Path, bundled: Option<PathBuf>) -> Vec<(PathBuf, bool)> {
    let mut roots = vec![(state.join("plugins"), false)];
    roots.extend(bundled.map(|root| (root, true)));
    roots
}

/// `<dir of the host executable>/host-plugins`, and in a debug build this
/// repository's `host-plugins` when the executable has no copy of its own.
fn bundled_root() -> Option<PathBuf> {
    if let Some(beside) = exe_dir().map(|dir| dir.join("host-plugins"))
        && beside.is_dir()
    {
        return Some(beside);
    }
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../host-plugins");
    (cfg!(debug_assertions) && repository.is_dir()).then_some(repository)
}

/// The folder the host executable sits in.
pub(crate) fn exe_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.parent().map(Path::to_owned)
}

fn record(found: &Found, enabled: bool, configured: &Configured) -> w::Plugin {
    w::Plugin {
        id: found.manifest.id.clone(),
        enabled,
        label: found.manifest.name.clone(),
        version: found.manifest.version.clone(),
        description: found.manifest.description.clone(),
        capabilities: found.manifest.capabilities(),
        settings: configured.fields.clone(),
        bundled: found.bundled,
        problem: configured.problem.clone(),
        ..Default::default()
    }
}

/// Brings the stored plugin records in line with the folders on disk and
/// returns them: new folders are recorded disabled, a changed plugin has its
/// record refreshed, and records whose folder is gone are dropped.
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
/// An installed or replaced plugin waits disabled until the person enables it
/// again, and what was allowed for its tools goes with the old contents. Any
/// change to a plugin's settings withdraws what was allowed for its receivers,
/// so a value the person now chose is never used under an older allow.
/// Unpacking and copying run off the actor, so conversations go on meanwhile.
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
    let unpacked = {
        let staging = staging.clone();
        tokio::task::spawn_blocking(move || unpack(&archive, &staging)).await?
    };
    let manifest = match unpacked {
        Ok(manifest) => manifest,
        Err(error) => {
            let _gone = tokio::fs::remove_dir_all(&staging).await;
            tracing::warn!(%error, "plugin archive rejected");
            return Err(crate::error::reject(ene_rpc::ErrorReason::InvalidPlugin));
        }
    };
    let id = manifest.id.clone();
    {
        let check = id.clone();
        let bundled = host
            .call(move |actor| {
                Box::pin(async move { Ok(bundled_ids(actor).await?.contains(&check)) })
            })
            .await?;
        if bundled {
            let _gone = tokio::fs::remove_dir_all(&staging).await;
            return Err(conflict("a bundled plugin cannot be replaced"));
        }
    }
    {
        let id = id.clone();
        // A plugin that is not installed yet has nothing to switch off.
        host.call(move |actor| Box::pin(switch(actor, id, false)))
            .await
            .ok();
    }
    let target = manifest::folder(&state, &id);
    tokio::task::spawn_blocking(move || replace(&staging, &target)).await??;
    host.call(move |actor| {
        Box::pin(async move {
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
    sync(&actor.db, &actor.state).await?;
    let current = installed(&actor.db, &actor.state)
        .await?
        .into_iter()
        .find(|plugin| plugin.record.id == change.id)
        .ok_or_else(|| invalid("no plugin with that id is installed"))?;
    let id = current.record.id.clone();
    save_settings(actor, &current, &change).await?;
    let mut tx = actor.db.begin().await?;
    let mut plugin = store::get::<w::Plugin>(&mut tx, "plugin", &id)
        .await?
        .ok_or_else(|| invalid("no plugin with that id is installed"))?;
    if let Some(enabled) = change.enabled
        && plugin.enabled != enabled
    {
        plugin.enabled = enabled;
        store::put_setting(&mut tx, &mut plugin).await?;
    }
    tx.commit().await?;
    if !change.settings.is_empty() {
        actor.approvals.revision += 1;
        crate::approval::revoke(actor, &[format!("plugin/{id}")], false).await?;
    }
    restart(actor, &id, Some(&current.manifest)).await;
    sync(&actor.db, &actor.state)
        .await?
        .into_iter()
        .find(|record| record.id == id)
        .ok_or_else(|| invalid("the plugin did not save"))
}

/// Saves the setting values a plugin change carries: a secret to the host's
/// credential store, any other value to the store, and an empty value removes
/// the saved one. A key the plugin does not declare, or a value outside its
/// choices, is refused before anything is written.
async fn save_settings(actor: &Actor, plugin: &Installed, change: &w::PluginChange) -> Result<()> {
    let id = plugin.record.id.as_str();
    let mut values = Vec::new();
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
            secrets.push((account(id, key), (!value.is_empty()).then(|| value.clone())));
        } else {
            values.push((key.clone(), value.clone()));
        }
    }
    if !secrets.is_empty() {
        let state = actor.state.clone();
        tokio::task::spawn_blocking(move || {
            for (account, secret) in secrets {
                crate::keyring::set_secret(&state, &account, secret.as_deref())?;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
    }
    let mut db = actor.db.acquire().await?;
    for (key, value) in values {
        let record = format!("{id}/{key}");
        if value.is_empty() {
            store::delete(&mut db, SETTING_KIND, &record).await?;
        } else {
            let saved = Saved {
                plugin: id.to_owned(),
                key,
                value,
            };
            store::put(&mut db, SETTING_KIND, &record, &saved).await?;
        }
    }
    Ok(())
}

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

/// Stops whatever the plugin was running, so a changed plugin starts afresh:
/// its provider processes and its MCP servers.
async fn restart(actor: &Actor, id: &str, manifest: Option<&Manifest>) {
    actor.models.processes.forget(id).await;
    let servers: Vec<String> = manifest.map_or_else(Vec::new, |manifest| {
        manifest.mcp_servers.keys().cloned().collect()
    });
    for name in servers {
        actor.models.mcp.evict(&format!("plugin/{id}.{name}")).await;
    }
}

/// The ids of the plugins that ship with the host.
async fn bundled_ids(actor: &Actor) -> Result<Vec<String>> {
    Ok(discover(&actor.state)
        .await?
        .into_iter()
        .filter(|plugin| plugin.bundled)
        .map(|plugin| plugin.manifest.id)
        .collect())
}

/// Removes a plugin's folder as well as its record, every rule for it and the
/// settings it saved. What the host ships with stays.
pub(crate) async fn delete_plugin(actor: &mut Actor, request: w::Id) -> Result<w::Empty> {
    let current = installed(&actor.db, &actor.state)
        .await?
        .into_iter()
        .find(|plugin| plugin.record.id == request.id);
    if current.as_ref().is_some_and(|plugin| plugin.record.bundled) {
        return Err(conflict("a bundled plugin cannot be deleted"));
    }
    let manifest = current.as_ref().map(|plugin| plugin.manifest.clone());
    let folder = manifest::folder(&actor.state, &request.id);
    let id = request.id.clone();
    let deleted = actor.delete_record("plugin", request).await?;
    restart(actor, &id, manifest.as_ref()).await;
    crate::approval::revoke(actor, &[format!("plugin/{id}")], true).await?;
    forget_settings(actor, &id, manifest.as_ref()).await?;
    if folder.join("plugin.json").is_file() {
        tokio::fs::remove_dir_all(folder).await?;
    }
    Ok(deleted)
}

/// Drops everything a plugin's settings left behind: its saved values and the
/// credentials it kept for a sensitive one.
async fn forget_settings(actor: &Actor, id: &str, manifest: Option<&Manifest>) -> Result<()> {
    let mut db = actor.db.acquire().await?;
    for saved in store::list::<Saved>(&mut db, SETTING_KIND).await? {
        if saved.plugin == id {
            store::delete(&mut db, SETTING_KIND, &format!("{id}/{}", saved.key)).await?;
        }
    }
    drop(db);
    let Some(manifest) = manifest else {
        return Ok(());
    };
    let accounts: Vec<String> = manifest
        .user_config
        .iter()
        .filter(|(_, setting)| setting.sensitive)
        .map(|(key, _)| account(id, key))
        .collect();
    if accounts.is_empty() {
        return Ok(());
    }
    let state = actor.state.clone();
    tokio::task::spawn_blocking(move || {
        for account in accounts {
            crate::keyring::set_secret(&state, &account, None)?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    Ok(())
}

fn unpack(archive: &[u8], staging: &Path) -> Result<Manifest> {
    let archive = std::io::Cursor::new(archive);
    crate::local::download::unzip(archive, staging, UNPACKED_FILES, UNPACKED_BYTES)?;
    Manifest::read(staging)
}

/// Puts the unpacked folder in place of the old one, which comes back when
/// the move fails.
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

    #[tokio::test]
    async fn found_folders_start_disabled_and_vanished_ones_are_dropped() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
        let db = host
            .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
            .await?;
        let dir = state.path().join("plugins/acme");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("plugin.json"),
            r#"{"id":"acme","name":"Acme","hooks":{"after_tool":[["true"]]}}"#,
        )?;
        let listed = sync(&db, state.path()).await?;
        let acme = listed
            .iter()
            .find(|plugin| plugin.id == "acme")
            .context("acme")?;
        assert!(!acme.enabled);
        assert!(!acme.bundled);
        assert_eq!(acme.capabilities, ["hook"]);
        assert!(enabled(&db, state.path()).await?.is_empty());
        std::fs::remove_dir_all(&dir)?;
        assert!(
            !sync(&db, state.path())
                .await?
                .iter()
                .any(|plugin| plugin.id == "acme")
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// A plugin of the host's own is listed as such, and starts disabled.
    #[tokio::test]
    async fn the_plugins_the_host_ships_are_listed_but_not_enabled() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
        let db = host
            .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
            .await?;
        let listed = sync(&db, state.path()).await?;
        let bundled: Vec<_> = listed.iter().filter(|plugin| plugin.bundled).collect();
        assert!(!bundled.is_empty(), "the host ships host-plugins");
        assert!(bundled.iter().all(|plugin| !plugin.enabled));
        assert!(bundled.iter().any(|plugin| plugin.id == "web-search"));
        // Its settings are what its `plugin.json` declares, and the required
        // one with a default leaves no problem behind.
        let search = bundled
            .iter()
            .find(|plugin| plugin.id == "web-search")
            .context("web-search")?;
        assert!(search.problem.is_empty(), "{}", search.problem);
        assert!(
            search
                .settings
                .iter()
                .any(|setting| setting.key == "provider" && setting.value == "mwmbl")
        );
        off(&host, running).await
    }

    async fn off(host: &Host, running: tokio::task::JoinHandle<()>) -> Result<()> {
        host.shutdown.cancel();
        running.await?;
        Ok(())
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

    fn install(archive: Vec<u8>) -> w::PluginChange {
        w::PluginChange {
            archive: Some(archive),
            ..Default::default()
        }
    }

    const MANIFEST: &str = r#"{"id":"acme","name":"Acme","hooks":{"after_tool":[["true"]]}}"#;

    /// A plugin whose one server declares a fixed choice and a secret.
    const SETTINGS: &str = r#"{"id":"acme","name":"Acme",
        "user_config":{
            "provider":{"title":"Provider","choices":["a","b"],"default":"a"},
            "api_key":{"title":"API キー","sensitive":true,"required":true}},
        "mcp_servers":{"files":{"command":["true"],"env":{"KEY":"${user_config.api_key}"}}}}"#;

    #[tokio::test]
    async fn a_replaced_plugin_waits_disabled_and_loses_what_was_allowed() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
        let plugin = put_plugin(&host, install(zipped(&[("plugin.json", MANIFEST)])?)).await?;
        assert!(!plugin.enabled);
        let enabled = put_plugin(
            &host,
            w::PluginChange {
                id: "acme".into(),
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await?;
        assert!(enabled.enabled);
        host.call(|actor| {
            Box::pin(async move {
                actor
                    .put_rule(w::Rule {
                        receiver: "plugin/acme.files".into(),
                        operation: "read".into(),
                        effect: w::RuleEffect::Allow.into(),
                        ..Default::default()
                    })
                    .await
            })
        })
        .await?;

        let replaced = zipped(&[("plugin.json", MANIFEST), ("bin/tool", "new")])?;
        let plugin = put_plugin(&host, install(replaced)).await?;
        assert!(!plugin.enabled);
        assert_eq!(
            std::fs::read_to_string(state.path().join("plugins/acme/bin/tool"))?,
            "new"
        );
        let rules = host.call(|actor| Box::pin(actor.settings())).await?.rules;
        assert!(
            rules
                .iter()
                .all(|rule| !rule.receiver.starts_with("plugin/acme"))
        );
        off(&host, running).await
    }

    #[tokio::test]
    async fn an_archive_that_writes_outside_its_folder_or_starts_enabled_is_refused() -> Result<()>
    {
        let state = tempfile::tempdir()?;
        let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
        let escaping = zipped(&[("plugin.json", MANIFEST), ("../escaped", "x")])?;
        assert!(put_plugin(&host, install(escaping)).await.is_err());
        assert!(!state.path().join("plugins/escaped").exists());
        assert!(!state.path().join("escaped").exists());
        let enabled = w::PluginChange {
            enabled: Some(true),
            ..install(zipped(&[("plugin.json", MANIFEST)])?)
        };
        assert!(put_plugin(&host, enabled).await.is_err());
        assert!(!state.path().join("plugins/acme").exists());
        let leftovers = std::fs::read_dir(state.path().join("plugins"))?.count();
        assert_eq!(leftovers, 0);
        off(&host, running).await
    }

    /// Installing over, or deleting, a plugin the host ships with is refused.
    #[tokio::test]
    async fn a_bundled_plugin_cannot_be_replaced_or_deleted() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
        let bundled = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../host-plugins/web-search/plugin.json"),
        )?;
        let overwrite = w::PluginChange {
            id: "web-search".into(),
            archive: Some(zipped(&[("plugin.json", &bundled)])?),
            ..Default::default()
        };
        assert!(put_plugin(&host, overwrite).await.is_err());
        assert!(
            host.call(|actor| {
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
            .await
            .is_err()
        );
        assert!(
            bundled_ids_of(&host)
                .await?
                .contains(&"web-search".to_owned())
        );
        off(&host, running).await
    }

    async fn bundled_ids_of(host: &Host) -> Result<Vec<String>> {
        host.call(|actor| Box::pin(bundled_ids(actor))).await
    }

    /// Writes `<root>/<id>/plugin.json` with `manifest`.
    fn folder(root: &Path, id: &str, manifest: &str) -> Result<PathBuf> {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("plugin.json"), manifest)?;
        Ok(dir)
    }

    /// A plugin the host ships with wins over an installed copy of the same
    /// id: the installed copy would otherwise inherit the bundled record's
    /// switch and rules, and the install refusal would no longer see the id.
    #[tokio::test]
    async fn a_bundled_plugin_wins_over_an_installed_copy_with_its_id() -> Result<()> {
        let state = tempfile::tempdir()?;
        let bundled = tempfile::tempdir()?;
        let installed = folder(
            &state.path().join("plugins"),
            "acme",
            r#"{"id":"acme","name":"Acme (installed)","hooks":{"after_tool":[["true"]]}}"#,
        )?;
        let shipped = folder(
            bundled.path(),
            "acme",
            r#"{"id":"acme","name":"Acme","providers":[]}"#,
        )?;
        let found = discover_in(state.path(), Some(bundled.path().to_owned())).await?;
        let [acme] = found.as_slice() else {
            anyhow::bail!("one plugin expected, found {}", found.len());
        };
        assert_eq!(acme.manifest.id, "acme");
        assert!(acme.bundled, "the copy the host ships with wins");
        assert_eq!(acme.dir, shipped, "read from the host's own folder");
        assert_eq!(acme.manifest.name, "Acme");
        assert_ne!(acme.dir, installed);
        Ok(())
    }

    /// The refusal to install over a plugin the host ships with still sees the
    /// id when a folder of the same id sits among the installed ones.
    ///
    /// The actor reads the host's own folder itself, so this pins the bundled
    /// id the host really ships.
    #[tokio::test]
    async fn an_installed_copy_does_not_hide_a_bundled_plugin_from_the_refusal() -> Result<()> {
        let state = tempfile::tempdir()?;
        let shadow = folder(
            &state.path().join("plugins"),
            "web-search",
            r#"{"id":"web-search","name":"Web search (installed)","providers":[]}"#,
        )?;
        let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
        assert!(
            bundled_ids_of(&host)
                .await?
                .contains(&"web-search".to_owned()),
            "a folder with the bundled id does not hide it"
        );
        // The record the shadowed folder is listed with is the bundled one.
        let listed = host
            .call(|actor| Box::pin(sync(&actor.db, &actor.state)))
            .await?;
        let search = listed
            .iter()
            .find(|plugin| plugin.id == "web-search")
            .context("web-search")?;
        assert!(search.bundled);
        let bundled: Manifest = serde_json::from_slice(&std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../host-plugins/web-search/plugin.json"),
        )?)?;
        assert_eq!(search.label, bundled.name);
        assert_ne!(search.label, "Web search (installed)");
        // Installing over the bundled plugin is refused all the same.
        let overwrite = w::PluginChange {
            id: "web-search".into(),
            archive: Some(zipped(&[(
                "plugin.json",
                &std::fs::read_to_string(shadow.join("plugin.json"))?,
            )])?),
            ..Default::default()
        };
        assert!(put_plugin(&host, overwrite).await.is_err());
        off(&host, running).await
    }

    /// A secret is kept without ever coming back, and a value the settings of
    /// a plugin's tools could change withdraws what was allowed for them.
    #[tokio::test]
    async fn saving_a_setting_withdraws_what_was_allowed_and_never_returns_a_secret() -> Result<()>
    {
        // The in-memory credential store keeps the test off the owner's
        // keychain.
        crate::keyring::use_session_store();
        let state = tempfile::tempdir()?;
        let (host, running) = crate::actor::Actor::start(state.path().to_owned()).await?;
        let plugin = put_plugin(&host, install(zipped(&[("plugin.json", SETTINGS)])?)).await?;
        // A required secret that is not saved keeps the servers from starting.
        assert!(plugin.problem.contains("API キー"), "{}", plugin.problem);
        let enabled = change(&host, "acme", Some(true), &[]).await?;
        assert!(enabled.enabled);
        assert!(enabled.problem.contains("API キー"));
        host.call(|actor| {
            Box::pin(async move {
                actor
                    .put_rule(w::Rule {
                        receiver: "plugin/acme.files".into(),
                        operation: "run".into(),
                        effect: w::RuleEffect::Allow.into(),
                        ..Default::default()
                    })
                    .await
            })
        })
        .await?;
        let revision = host
            .call(|actor| Box::pin(async { Ok(actor.approvals.revision) }))
            .await?;

        let saved = change(&host, "acme", None, &[("api_key", "secret-value")]).await?;
        assert!(saved.problem.is_empty(), "{}", saved.problem);
        let key = saved
            .settings
            .iter()
            .find(|setting| setting.key == "api_key")
            .context("api_key")?;
        assert!(key.sensitive && key.configured);
        assert!(
            key.value.is_empty(),
            "a secret is never sent back to the client"
        );
        // Nothing is left in the returned record either.
        assert!(!serde_json::to_string(&saved)?.contains("secret-value"));
        let rules = host.call(|actor| Box::pin(actor.settings())).await?.rules;
        assert!(rules.is_empty(), "the allow for the plugin's tools went");
        assert!(
            host.call(|actor| Box::pin(async move { Ok(actor.approvals.revision) }))
                .await?
                > revision
        );
        // A value outside the choices, and a key no setting declares, are
        // refused.
        assert!(
            change(&host, "acme", None, &[("provider", "c")])
                .await
                .is_err()
        );
        assert!(
            change(&host, "acme", None, &[("unknown", "x")])
                .await
                .is_err()
        );
        // An empty value forgets the secret again.
        let cleared = change(&host, "acme", None, &[("api_key", "")]).await?;
        let key = cleared
            .settings
            .iter()
            .find(|setting| setting.key == "api_key")
            .context("api_key")?;
        assert!(!key.configured);
        off(&host, running).await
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
}
