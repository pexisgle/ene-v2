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
    actor::Actor,
    error::{conflict, invalid},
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
                .unwrap_or_else(|| record(&manifest, &dir, false));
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

fn record(manifest: &Manifest, dir: &Path, enabled: bool) -> w::Plugin {
    w::Plugin {
        id: manifest.id.clone(),
        path: dir.to_string_lossy().into_owned(),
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
    for (dir, manifest) in &found {
        let old = stored.iter().find(|record| record.id == manifest.id);
        let mut fresh = record(manifest, dir, old.is_some_and(|old| old.enabled));
        fresh.revision = old.map_or(0, |old| old.revision);
        if old != Some(&fresh) {
            store::put_setting(&mut tx, fresh.revision, &mut fresh).await?;
        }
        current.push(fresh);
    }
    for gone in stored
        .iter()
        .filter(|record| !found.iter().any(|(_, manifest)| manifest.id == record.id))
    {
        store::delete(&mut tx, "plugin", &gone.id, gone.revision).await?;
    }
    tx.commit().await?;
    Ok(current)
}

/// Installs the folder `path` names, when it is set, then stores the switch.
pub(crate) async fn put_plugin(actor: &mut Actor, request: w::PluginChange) -> Result<w::Plugin> {
    let key = store::key(request.mutation.as_option())?;
    let hash = store::fingerprint(&("put_plugin", &request))?;
    let change = request
        .plugin
        .into_option()
        .ok_or_else(|| invalid("plugin required"))?;
    {
        let mut tx = actor.db.begin().await?;
        if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
            return Ok(saved);
        }
    }
    let source = PathBuf::from(change.path.trim());
    let target = manifest::folder(&actor.state, &change.id);
    if !change.path.trim().is_empty() && source != target {
        let manifest = Manifest::read(&source).map_err(|error| {
            tracing::warn!(%error, "plugin folder rejected");
            invalid("the folder has no valid plugin.json")
        })?;
        if manifest.id != change.id {
            return Err(invalid("plugin id differs from its plugin.json"));
        }
        let state = actor.state.clone();
        tokio::task::spawn_blocking(move || install(&source, &state, &manifest.id)).await??;
    }
    sync(&actor.db, &actor.state).await?;
    let mut tx = actor.db.begin().await?;
    let mut plugin = store::get::<w::Plugin>(&mut tx, "plugin", &change.id)
        .await?
        .ok_or_else(|| invalid("no plugin with that id is installed"))?;
    if key.revision != 0 && key.revision != plugin.revision {
        return Err(conflict("plugin changed since it was read"));
    }
    if plugin.enabled != change.enabled {
        plugin.enabled = change.enabled;
        store::put_setting(&mut tx, plugin.revision, &mut plugin).await?;
    }
    store::acknowledge(&mut tx, &key.request_key, &hash, &plugin).await?;
    tx.commit().await?;
    actor.models.processes.forget(&plugin.id).await;
    Ok(plugin)
}

/// Removes a plugin's folder as well as its record.
pub(crate) async fn delete_plugin(
    actor: &mut Actor,
    request: w::DeleteRequest,
) -> Result<w::Empty> {
    let folder = manifest::folder(&actor.state, &request.id);
    let id = request.id.clone();
    let deleted = actor.delete_record("plugin", request).await?;
    actor.models.processes.forget(&id).await;
    if folder.join("plugin.json").is_file() {
        tokio::fs::remove_dir_all(folder).await?;
    }
    Ok(deleted)
}

fn install(source: &Path, state: &Path, id: &str) -> Result<()> {
    let target = manifest::folder(state, id);
    let staging = state.join("plugins").join(format!(".{id}.new"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    copy_dir(source, &staging)?;
    if target.exists() {
        std::fs::remove_dir_all(&target)?;
    }
    std::fs::rename(&staging, &target)?;
    Ok(())
}

fn copy_dir(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let to = target.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &to)?;
        }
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
}
