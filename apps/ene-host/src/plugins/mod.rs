mod installation;
mod services;

pub(crate) use installation::retire;

pub(crate) use services::PluginServices;

use crate::{
    error::{conflict, invalid},
    plugin_runtime::Package,
    store,
};
use anyhow::Result;
use ene_plugin::{
    CharacterAction, CharacterEvent, CharacterTarget, EntryPoint, Event, Extension, Target,
};
use ene_rpc as w;
use sqlx::SqlitePool;
use std::{path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

const MAX_EVENT_PLUGINS: usize = 8;
const HOOK_TIMEOUT: Duration = Duration::from_millis(500);
const CHARACTER_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn put_plugin(
    host: crate::actor::Host,
    request: w::PluginChange,
) -> Result<w::Plugin> {
    let mutation = store::key(request.mutation.as_option())?.clone();
    let hash = store::fingerprint(&("put_plugin", &request))?;
    let mut plugin = request
        .plugin
        .into_option()
        .ok_or_else(|| invalid("plugin required"))?;
    let (saved, previous, state) = host
        .call({
            let id = plugin.id.clone();
            let key = mutation.request_key.clone();
            let hash = hash.clone();
            move |actor| {
                Box::pin(async move {
                    let mut db = actor.db.acquire().await?;
                    let saved = store::replay::<w::Plugin>(&mut db, &key, &hash).await?;
                    let previous = store::get::<w::Plugin>(&mut db, "plugin", &id).await?;
                    Ok((saved, previous, actor.state.clone()))
                })
            }
        })
        .await?;
    if let Some(saved) = saved {
        return Ok(saved);
    }
    let previous_path = previous.as_ref().map(|plugin| plugin.path.clone());
    let revision = mutation.revision;
    crate::configuration::staged(
        move || {
            let path = std::path::PathBuf::from(&plugin.path);
            let package = Package::load(&path)?;
            if !plugin.id.is_empty() && plugin.id != package.manifest.id {
                return Err(invalid("plugin package ID differs from its registration"));
            }
            plugin.id = package.manifest.id.clone();
            plugin.label = package.manifest.name.clone();
            plugin.package_digest = package.revision.clone();
            plugin.revision = revision + 1;
            plugin.destinations = package
                .manifest
                .entrypoints
                .iter()
                .flat_map(|entry| entry.provider.iter())
                .flat_map(|provider| provider.destinations.iter().cloned())
                .collect();
            plugin.destinations.sort();
            plugin.destinations.dedup();
            plugin.capabilities = package
                .manifest
                .entrypoints
                .iter()
                .flat_map(|entry| entry.provides.iter())
                .map(|extension| format!("{extension:?}"))
                .collect();
            plugin.capabilities.sort();
            plugin.capabilities.dedup();

            let installed = if previous.as_ref().is_some_and(|old| {
                old.path == plugin.path
                    && old.package_digest == plugin.package_digest
                    && installation::is_installed(&state, std::path::Path::new(&old.path))
            }) {
                None
            } else {
                plugin.path = installation::install(&state, &package)?;
                Some(plugin.path.clone())
            };

            let copied = installed.is_some();
            Ok(((plugin, copied), installed, move |path: String| {
                installation::retire(&state, &path);
            }))
        },
        async move |(plugin, copied), accept| {
            host.call(move |actor| {
                Box::pin(async move {
                    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
                    if let Some(saved) =
                        store::replay(&mut tx, &mutation.request_key, &hash).await?
                    {
                        return Ok(saved);
                    }
                    let current = store::get::<w::Plugin>(&mut tx, "plugin", &plugin.id).await?;
                    if current.as_ref().map(|item| &item.path) != previous_path.as_ref() {
                        return Err(conflict("plugin registration changed"));
                    }
                    store::put(&mut tx, "plugin", &plugin.id, mutation.revision, &plugin).await?;
                    store::acknowledge(&mut tx, &mutation.request_key, &hash, &plugin).await?;
                    tx.commit().await?;
                    let _closed = accept.send(if copied { previous_path } else { None });
                    Ok(plugin)
                })
            })
            .await
        },
    )
    .await
}

async fn event_plugins(db: &SqlitePool, extension: Extension) -> Result<Vec<w::Plugin>> {
    let capability = format!("{extension:?}");
    let mut read = db.acquire().await?;
    let plugins = store::list::<w::Plugin>(&mut read, "plugin").await?;
    Ok(plugins
        .into_iter()
        .filter(|plugin| plugin.enabled && plugin.capabilities.contains(&capability))
        .take(MAX_EVENT_PLUGINS)
        .collect())
}

pub(crate) async fn load_registered(plugin: &w::Plugin) -> Result<Option<Package>> {
    let path = PathBuf::from(&plugin.path);
    let loaded = tokio::task::spawn_blocking(move || Package::load(&path)).await?;
    Ok(loaded
        .ok()
        .filter(|package| package.revision == plugin.package_digest))
}

pub(crate) fn host_entrypoints(
    package: &Package,
    extension: Extension,
) -> impl Iterator<Item = &EntryPoint> {
    package
        .manifest
        .entrypoints
        .iter()
        .filter(move |entry| entry.target == Target::Host && entry.provides.contains(&extension))
}

pub(crate) async fn hooks(
    db: &SqlitePool,
    event: ene_plugin::HookEvent,
    cancel: &CancellationToken,
) -> Vec<ene_plugin::HookDecision> {
    let work = async {
        let mut replies = Vec::new();
        for plugin in event_plugins(db, Extension::Hook).await? {
            let Ok(Some(package)) = load_registered(&plugin).await else {
                continue;
            };
            let services = PluginServices::new(plugin.id, db.clone());
            for entry in host_entrypoints(&package, Extension::Hook) {
                let reply = crate::plugin_tools::invoke(
                    &package,
                    &entry.id,
                    ene_plugin::Operation::Hook {
                        event: event.clone(),
                    },
                    services.clone(),
                    cancel,
                )
                .await;
                if let Ok((value, _)) = reply
                    && let Ok(decision) = serde_json::from_value(value)
                {
                    replies.push(decision);
                }
            }
        }
        Ok::<_, anyhow::Error>(replies)
    };
    match tokio::time::timeout(HOOK_TIMEOUT, work).await {
        Ok(Ok(decisions)) => decisions,
        _ => Vec::new(),
    }
}

pub(crate) struct CharacterReaction {
    pub(crate) plugin_id: String,
    pub(crate) plugin_revision: i64,
    pub(crate) package_digest: String,
    pub(crate) action: CharacterAction,
}

/// Invokes the enabled host character plugins within the dispatch deadline.
pub(crate) async fn character(
    db: &SqlitePool,
    target: CharacterTarget,
    event: CharacterEvent,
    cancel: &CancellationToken,
) -> Vec<CharacterReaction> {
    let work = async {
        let mut actions = Vec::new();
        for plugin in event_plugins(db, Extension::Character).await? {
            let Ok(Some(package)) = load_registered(&plugin).await else {
                continue;
            };
            let services = PluginServices::new(plugin.id.clone(), db.clone());
            for entry in host_entrypoints(&package, Extension::Character) {
                let reply = crate::plugin_tools::invoke(
                    &package,
                    &entry.id,
                    ene_plugin::Operation::Character {
                        target: target.clone(),
                        event: event.clone(),
                    },
                    services.clone(),
                    cancel,
                )
                .await;
                let Ok((_, events)) = reply else {
                    continue;
                };
                actions.extend(events.into_iter().filter_map(|event| match event {
                    Event::Character {
                        target: addressee,
                        action,
                    } if addressee == target => Some(CharacterReaction {
                        plugin_id: plugin.id.clone(),
                        plugin_revision: plugin.revision,
                        package_digest: plugin.package_digest.clone(),
                        action,
                    }),
                    _ => None,
                }));
            }
        }
        Ok::<_, anyhow::Error>(actions)
    };
    match tokio::time::timeout(CHARACTER_TIMEOUT, work).await {
        Ok(Ok(actions)) => actions,
        _ => Vec::new(),
    }
}

pub(crate) async fn observe_tool(
    host: &crate::actor::Host,
    operation: &crate::approval::Operation,
    tool: &str,
    result: Option<bool>,
) {
    let db = host
        .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
        .await;
    let Ok(db) = db else {
        return;
    };
    let companion_id = operation.companion.clone();
    let tool_name = tool.to_owned();
    let event = match result {
        Some(is_error) => ene_plugin::HookEvent::PostTool {
            companion_id,
            tool_name,
            is_error,
        },
        None => ene_plugin::HookEvent::PreTool {
            companion_id,
            tool_name,
        },
    };
    let _observed = hooks(&db, event, &operation.cancel).await;
}
