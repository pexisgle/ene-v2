pub(crate) mod catalog;
mod registration;
#[cfg(test)]
mod registration_tests;
pub(crate) use registration::put_plugin;
pub(crate) mod provider;
pub mod runtime;
mod services;
pub(crate) mod tools;

pub(crate) use services::PluginServices;

use crate::{plugins::runtime::Package, store};
use anyhow::{Context as _, Result};
use ene_plugin::{
    CharacterAction, CharacterEvent, CharacterTarget, EntryPoint, Event, Extension, Target,
};
use ene_plugin_runtime::PluginRoots;
use ene_rpc as w;
use sqlx::SqlitePool;
use std::{path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

const MAX_EVENT_PLUGINS: usize = 8;
const HOOK_TIMEOUT: Duration = Duration::from_millis(500);
const CHARACTER_TIMEOUT: Duration = Duration::from_secs(5);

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

pub(crate) fn roots_for_data(data: &std::path::Path) -> Result<PluginRoots> {
    let roots = PluginRoots::for_data(data)?;
    // Cargo test binaries live in the compiler's intermediates directory.
    #[cfg(test)]
    let roots = PluginRoots {
        bundled: PathBuf::from(env!("ENE_CARGO_PLUGIN_DIR")),
        ..roots
    };
    Ok(roots)
}

pub(crate) fn roots(db: &SqlitePool) -> Result<PluginRoots> {
    let options = db.connect_options();
    roots_for_data(
        options
            .get_filename()
            .parent()
            .context("missing host data directory")?,
    )
}

pub(crate) async fn load_registered(
    db: &SqlitePool,
    plugin: &w::Plugin,
) -> Result<Option<Package>> {
    let roots = roots(db)?;
    let path = PathBuf::from(&plugin.path);
    let loaded = tokio::task::spawn_blocking(move || roots.load(&path)).await?;
    let package = loaded.ok().filter(|package| {
        package.manifest.id == plugin.id && package.revision == plugin.package_digest
    });
    if package.is_none() {
        tracing::warn!(plugin_id = %plugin.id, "registered plugin package no longer loads");
    }
    Ok(package)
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
            let Ok(Some(package)) = load_registered(db, &plugin).await else {
                continue;
            };
            let services = PluginServices::new(plugin.id.clone(), db.clone());
            for entry in host_entrypoints(&package, Extension::Hook) {
                let reply = crate::plugins::tools::invoke(
                    &package,
                    &entry.id,
                    ene_plugin::Operation::Hook {
                        event: event.clone(),
                    },
                    services.clone(),
                    cancel,
                )
                .await;
                match reply.map(|(value, _)| serde_json::from_value(value)) {
                    Ok(Ok(decision)) => replies.push(decision),
                    _ => {
                        tracing::warn!(plugin_id = %plugin.id, entrypoint = %entry.id, "plugin hook failed")
                    }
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
            let Ok(Some(package)) = load_registered(db, &plugin).await else {
                continue;
            };
            let services = PluginServices::new(plugin.id.clone(), db.clone());
            for entry in host_entrypoints(&package, Extension::Character) {
                let reply = crate::plugins::tools::invoke(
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
                    tracing::warn!(plugin_id = %plugin.id, entrypoint = %entry.id, "character plugin failed");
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
