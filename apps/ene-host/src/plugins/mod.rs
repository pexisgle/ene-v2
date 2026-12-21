//! Host plugins: folders under `<state>/plugins/`, each declared by a
//! `plugin.json`. A plugin adds model providers, MCP servers, ACP agents and
//! hook commands; anything it runs is a child process of the host.
//!
//! A folder found on disk starts disabled: the operator enables it in
//! settings after reviewing it, as with any extension they install.
mod hooks;
pub(crate) mod manifest;
mod provider;
mod rpc;

pub(crate) use hooks::{before_speech, before_tool, character, mask_perception, observe_tool};
pub(crate) use manifest::Manifest;
pub(crate) use provider::{PluginProvider, Processes};

use crate::{
    actor::{Actor, Host},
    error::invalid,
    store,
};
use anyhow::{Context as _, Result};
use ene_rpc as w;
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

pub(crate) struct Installed {
    pub record: w::Plugin,
    pub manifest: Manifest,
    pub dir: PathBuf,
}

/// The plugins on disk with their stored switch; a plugin that has no record
/// yet is listed as disabled.
pub(crate) async fn installed(db: &SqlitePool, state: &Path) -> Result<Vec<Installed>> {
    let records = store::list::<w::Plugin>(&mut *db.acquire().await?, "plugin").await?;
    let found = discover(state).await?;
    Ok(found
        .into_iter()
        .map(|(dir, manifest)| {
            let record = records
                .iter()
                .find(|record| record.id == manifest.id)
                .cloned()
                .unwrap_or_else(|| record(&manifest, false));
            Installed {
                record,
                manifest,
                dir,
            }
        })
        .collect())
}

/// The enabled plugins, in id order.
pub(crate) async fn enabled(db: &SqlitePool, state: &Path) -> Result<Vec<Installed>> {
    let mut plugins = installed(db, state).await?;
    plugins.retain(|plugin| plugin.record.enabled);
    Ok(plugins)
}

/// The MCP servers of the enabled plugins, as stdio connections whose id is
/// `plugin.<plugin>.<server>`. All of their tools are offered.
pub(crate) async fn mcp_connections(db: &SqlitePool, state: &Path) -> Result<Vec<w::Connection>> {
    let mut connections = Vec::new();
    for plugin in enabled(db, state).await? {
        for (name, server) in &plugin.manifest.mcp_servers {
            let Ok((command, args)) = server.command.resolve(&plugin.dir) else {
                continue;
            };
            connections.push(w::Connection {
                id: format!("plugin.{}.{name}", plugin.record.id),
                revision: plugin.record.revision,
                name: format!("{} / {name}", plugin.manifest.name),
                kind: w::ProviderKind::McpStdio.into(),
                command,
                args,
                cwd: plugin.dir.to_string_lossy().into_owned(),
                env: server.env.clone().into_iter().collect(),
                enabled: true,
                plugin_id: plugin.record.id.clone(),
                mcp_tools: Some(w::McpToolScope {
                    all: true,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            });
        }
    }
    Ok(connections)
}

async fn discover(state: &Path) -> Result<Vec<(PathBuf, Manifest)>> {
    let root = state.join("plugins");
    tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut found: Vec<_> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|dir| dir.join("plugin.json").is_file())
            .filter_map(|dir| match Manifest::read(&dir) {
                Ok(manifest) if dir.file_name() == Some(manifest.id.as_ref()) => {
                    Some((dir, manifest))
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
            .collect();
        found.sort_by(|a, b| a.1.id.cmp(&b.1.id));
        found
    })
    .await
    .context("plugin discovery stopped")
}

fn record(manifest: &Manifest, enabled: bool) -> w::Plugin {
    w::Plugin {
        id: manifest.id.clone(),
        enabled,
        label: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        capabilities: manifest.capabilities(),
        ..Default::default()
    }
}

/// Brings the stored plugin records in line with the folders on disk and
/// returns them: new folders are recorded disabled, and records whose folder
/// is gone are dropped.
pub(crate) async fn sync(db: &SqlitePool, state: &Path) -> Result<Vec<w::Plugin>> {
    let found = discover(state).await?;
    let mut tx = db.begin().await?;
    let stored = store::list::<w::Plugin>(&mut tx, "plugin").await?;
    let mut current = Vec::new();
    for (_, manifest) in &found {
        let old = stored.iter().find(|record| record.id == manifest.id);
        let mut fresh = record(manifest, old.is_some_and(|old| old.enabled));
        fresh.revision = old.map_or(0, |old| old.revision);
        if old != Some(&fresh) {
            store::put_setting(&mut tx, &mut fresh).await?;
        }
        current.push(fresh);
    }
    for gone in stored
        .iter()
        .filter(|record| !found.iter().any(|(_, manifest)| manifest.id == record.id))
    {
        store::delete(&mut tx, "plugin", &gone.id).await?;
    }
    tx.commit().await?;
    Ok(current)
}

/// The most a plugin's zip may hold, packed and unpacked.
const ARCHIVE_BYTES: usize = 32 << 20;
const UNPACKED_BYTES: u64 = 128 << 20;
const UNPACKED_FILES: usize = 2_000;

/// One plugin is installed at a time.
static INSTALLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Switches a plugin on or off, or installs one from its folder's zip.
///
/// An installed or replaced plugin waits disabled until the person enables
/// it again, and what was allowed for its tools goes with the old contents.
/// Unpacking and copying run off the actor, so conversations go on meanwhile.
pub(crate) async fn put_plugin(host: &Host, change: w::PluginChange) -> Result<w::Plugin> {
    let Some(archive) = change.archive else {
        let enabled = change
            .enabled
            .ok_or_else(|| invalid("a plugin change needs a switch or an archive"))?;
        return host
            .call(move |actor| Box::pin(switch(actor, change.id, enabled)))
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
        let id = id.clone();
        host.call(move |actor| Box::pin(switch(actor, id, false)))
            .await
            .ok();
    }
    let target = manifest::folder(&state, &id);
    tokio::task::spawn_blocking(move || replace(&staging, &target)).await??;
    host.call(move |actor| {
        Box::pin(async move {
            sync(&actor.db, &actor.state).await?;
            let prefix = format!("mcp/plugin.{id}");
            crate::approval::revoke(actor, &[prefix], false).await?;
            store::get::<w::Plugin>(&mut *actor.db.acquire().await?, "plugin", &id)
                .await?
                .ok_or_else(|| invalid("the plugin did not install"))
        })
    })
    .await
}

pub(crate) async fn switch(actor: &mut Actor, id: String, enabled: bool) -> Result<w::Plugin> {
    sync(&actor.db, &actor.state).await?;
    let mut tx = actor.db.begin().await?;
    let mut plugin = store::get::<w::Plugin>(&mut tx, "plugin", &id)
        .await?
        .ok_or_else(|| invalid("no plugin with that id is installed"))?;
    if plugin.enabled != enabled {
        plugin.enabled = enabled;
        store::put_setting(&mut tx, &mut plugin).await?;
    }
    tx.commit().await?;
    actor.models.processes.forget(&plugin.id).await;
    Ok(plugin)
}

/// Removes a plugin's folder as well as its record, and every rule for it.
pub(crate) async fn delete_plugin(actor: &mut Actor, request: w::Id) -> Result<w::Empty> {
    let folder = manifest::folder(&actor.state, &request.id);
    let id = request.id.clone();
    let deleted = actor.delete_record("plugin", request).await?;
    actor.models.processes.forget(&id).await;
    crate::approval::revoke(actor, &[format!("mcp/plugin.{id}")], true).await?;
    if folder.join("plugin.json").is_file() {
        tokio::fs::remove_dir_all(folder).await?;
    }
    Ok(deleted)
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
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].enabled);
        assert_eq!(listed[0].capabilities, ["hook"]);
        assert!(enabled(&db, state.path()).await?.is_empty());
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(sync(&db, state.path()).await?.len(), 0);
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
                        receiver: "mcp/plugin.acme.files".into(),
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
                .all(|rule| !rule.receiver.starts_with("mcp/plugin.acme"))
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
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
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
