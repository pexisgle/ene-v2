mod installation;
mod services;

pub(crate) use installation::retire;

pub(crate) use services::PluginServices;

use crate::{actor::Actor, configuration::save, error::invalid, plugin_runtime::Package, store};
use anyhow::Result;
use ene_plugin::{CharacterAction, CharacterEvent, CharacterTarget, Event, Extension, Target};
use ene_rpc as w;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Plugins one character event reaches, and how long it may take in total.
const CHARACTER_PLUGINS: usize = 8;
const CHARACTER_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) trait PluginCommands {
    async fn put_plugin(&mut self, request: w::PluginChange) -> Result<w::Plugin>;
}

impl PluginCommands for Actor {
    async fn put_plugin(&mut self, request: w::PluginChange) -> Result<w::Plugin> {
        let mutation = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_plugin", &request))?;
        let mut plugin = request
            .plugin
            .into_option()
            .ok_or_else(|| invalid("plugin required"))?;
        let mut db = self.db.acquire().await?;
        if let Some(saved) = store::replay(&mut db, &mutation.request_key, &hash).await? {
            return Ok(saved);
        }
        let previous: Option<w::Plugin> = store::get(&mut db, "plugin", &plugin.id).await?;
        drop(db);
        let path = std::path::PathBuf::from(&plugin.path);
        let package = tokio::task::spawn_blocking(move || Package::load(&path)).await??;
        if !plugin.id.is_empty() && plugin.id != package.manifest.id {
            return Err(invalid("plugin package ID differs from its registration"));
        }
        plugin.id = package.manifest.id.clone();
        plugin.label = package.manifest.name.clone();
        plugin.package_digest = package.revision.clone();
        plugin.revision = mutation.revision + 1;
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
        let id = plugin.id.clone();
        let installed = if previous.as_ref().is_some_and(|old| {
            old.path == plugin.path
                && old.package_digest == plugin.package_digest
                && installation::is_installed(&self.state, std::path::Path::new(&old.path))
        }) {
            None
        } else {
            let state = self.state.clone();
            let installed =
                tokio::task::spawn_blocking(move || installation::install(&state, &package))
                    .await??;
            plugin.path = installed
                .to_str()
                .ok_or_else(|| invalid("invalid installation path"))?
                .to_owned();
            Some(installed)
        };
        match save(&self.db, "plugin", mutation, &id, &hash, plugin).await {
            Ok(saved) => {
                if installed.is_some()
                    && let Some(previous) = previous
                {
                    retire(&self.state, &previous.path).await;
                }
                Ok(saved)
            }
            Err(error) => {
                if let Some(installed) = installed {
                    retire(&self.state, &installed.to_string_lossy()).await;
                }
                Err(error)
            }
        }
    }
}

pub(crate) async fn hooks(
    db: &sqlx::SqlitePool,
    event: ene_plugin::HookEvent,
    cancel: &tokio_util::sync::CancellationToken,
) -> Vec<ene_plugin::HookDecision> {
    let work = async {
        let mut read = db.acquire().await?;
        let plugins: Vec<w::Plugin> = store::list(&mut read, "plugin").await?;
        drop(read);
        let mut replies = Vec::new();
        for plugin in plugins
            .into_iter()
            .filter(|plugin| {
                plugin.enabled
                    && plugin
                        .capabilities
                        .iter()
                        .any(|capability| capability == "Hook")
            })
            .take(8)
        {
            let path = std::path::PathBuf::from(&plugin.path);
            let Ok(Ok(package)) = tokio::task::spawn_blocking(move || Package::load(&path)).await
            else {
                continue;
            };
            if package.revision != plugin.package_digest {
                continue;
            }
            for entry in &package.manifest.entrypoints {
                if entry.target != ene_plugin::Target::Host
                    || !entry.provides.contains(&ene_plugin::Extension::Hook)
                {
                    continue;
                }
                let reply = crate::plugin_tools::invoke(
                    &package,
                    &entry.id,
                    ene_plugin::Operation::Hook {
                        event: event.clone(),
                    },
                    PluginServices::new(plugin.id.clone(), db.clone()),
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
    match tokio::time::timeout(std::time::Duration::from_millis(500), work).await {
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
    db: &sqlx::SqlitePool,
    target: CharacterTarget,
    event: CharacterEvent,
    cancel: &CancellationToken,
) -> Vec<CharacterReaction> {
    let work = async {
        let plugins: Vec<w::Plugin> = {
            let mut read = db.acquire().await?;
            store::list(&mut read, "plugin").await?
        };
        let mut actions = Vec::new();
        for plugin in plugins
            .into_iter()
            .filter(|plugin| {
                plugin.enabled
                    && plugin
                        .capabilities
                        .iter()
                        .any(|capability| capability == "Character")
            })
            .take(CHARACTER_PLUGINS)
        {
            let path = std::path::PathBuf::from(&plugin.path);
            let Ok(Ok(package)) = tokio::task::spawn_blocking(move || Package::load(&path)).await
            else {
                continue;
            };
            if package.revision != plugin.package_digest {
                continue;
            }
            let services = PluginServices::new(plugin.id.clone(), db.clone());
            for entry in package.manifest.entrypoints.iter().filter(|entry| {
                entry.target == Target::Host && entry.provides.contains(&Extension::Character)
            }) {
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

pub(crate) trait ToolObservation {
    async fn observe_tool(
        &self,
        operation: &crate::approval::Operation,
        tool: &str,
        result: Option<bool>,
    );
}

impl ToolObservation for crate::actor::Host {
    async fn observe_tool(
        &self,
        operation: &crate::approval::Operation,
        tool: &str,
        result: Option<bool>,
    ) {
        let db = self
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
}
