//! Discovery and resolution of installed provider packages.
mod auth;
pub(crate) use auth::{validate_auth, validate_exchange};
mod discovery;
pub(crate) use discovery::ensure_bundled;
mod legacy;
pub(crate) use legacy::OLD_OPENAI_DIGEST;
mod permissions;
pub(crate) use permissions::auth_identity;
pub(super) use permissions::{metadata, validate};
#[cfg(test)]
mod tests;

use crate::{
    error::{conflict, denied, invalid, missing},
    model::{check_endpoint, presets},
    plugins::runtime::Package,
    store,
};
use anyhow::Result;
use ene_plugin::{Extension, Manifest, ProviderConfiguration, ProviderRoute};
use ene_rpc::{self as w, model_selection::Role};
use sqlx::SqlitePool;

const CHAT_ROLES: &[Role] = &[
    Role::Dialogue,
    Role::Work,
    Role::Reflection,
    Role::Perception,
    Role::Policy,
];

fn roles(extension: Extension) -> &'static [Role] {
    match extension {
        Extension::Llm => CHAT_ROLES,
        Extension::Tts => &[Role::Synthesis],
        Extension::Stt => &[Role::Transcription],
        Extension::Embedding => &[Role::Embedding],
        _ => &[],
    }
}

fn append(manifest: &Manifest, rows: &mut Vec<(u16, w::ProviderPreset)>) {
    for entry in &manifest.entrypoints {
        let Some(provider) = &entry.provider else {
            continue;
        };
        for (kind, operation) in &provider.operations {
            let Some(preset) = &operation.preset else {
                continue;
            };
            rows.push((
                preset.order,
                w::ProviderPreset {
                    kind: w::ProviderKind::Plugin.into(),
                    label: preset.label.clone(),
                    suggested_models: preset.suggested_models.clone(),
                    endpoint: preset.endpoint.clone(),
                    signup_url: preset.signup_url.clone(),
                    adapter: preset.adapter.clone(),
                    roles: roles(*kind).iter().copied().map(Into::into).collect(),
                    options_json: if preset.options.is_null() {
                        String::new()
                    } else {
                        preset.options.to_string()
                    },
                    embedding_dimensions: preset.embedding_dimensions,
                    model_embedding_dimensions: preset
                        .model_embedding_dimensions
                        .clone()
                        .into_iter()
                        .collect(),
                    plugin_id: manifest.id.clone(),
                    entrypoint: entry.id.clone(),
                    ..Default::default()
                },
            ));
        }
    }
}

fn finish(mut rows: Vec<(u16, w::ProviderPreset)>) -> w::ProviderList {
    rows.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.label.cmp(&right.1.label))
    });
    w::ProviderList {
        presets: rows
            .into_iter()
            .map(|(_, preset)| preset)
            .chain(presets::fallbacks())
            .collect(),
        ..Default::default()
    }
}

/// Effective presets backed by the package digest actually present in an allowed root.
pub(crate) async fn list(db: &SqlitePool) -> Result<w::ProviderList> {
    let plugins = store::list::<w::Plugin>(&mut *db.acquire().await?, "plugin").await?;
    let roots = super::roots(db)?;
    tokio::task::spawn_blocking(move || {
        let mut rows = Vec::new();
        for plugin in plugins.into_iter().filter(|plugin| plugin.enabled) {
            if let Ok(package) = roots.load(std::path::Path::new(&plugin.path))
                && package.manifest.id == plugin.id
                && package.revision == plugin.package_digest
            {
                append(&package.manifest, &mut rows);
            }
        }
        finish(rows)
    })
    .await
    .map_err(Into::into)
}

/// Only an effective bundled registration may inherit an old native connection's receiver.
pub(crate) async fn migration_presets(db: &SqlitePool) -> Result<Vec<(w::ProviderPreset, String)>> {
    let registrations = store::list::<w::Plugin>(&mut *db.acquire().await?, "plugin").await?;
    let roots = super::roots(db)?;
    tokio::task::spawn_blocking(move || {
        let mut result = Vec::new();
        for plugin in registrations {
            let path = std::path::Path::new(&plugin.path);
            if path.parent() == Some(roots.bundled.as_path())
                && let Ok(package) = roots.load(path)
                && package.manifest.id == plugin.id
                && package.revision == plugin.package_digest
            {
                let mut rows = Vec::new();
                append(&package.manifest, &mut rows);
                result.extend(
                    rows.into_iter()
                        .map(|(_, preset)| (preset, plugin.package_digest.clone())),
                );
            }
        }
        result
    })
    .await
    .map_err(Into::into)
}

pub(crate) struct ResolvedProvider {
    pub package: Package,
    pub plugin: w::Plugin,
    pub provider: ProviderConfiguration,
    pub extension: Extension,
    pub route: ProviderRoute,
    pub wasm_list: bool,
    pub endpoint: String,
    pub embedding_space: Option<String>,
}

impl ResolvedProvider {
    pub(crate) fn embedding_width(&self, model: &str) -> u32 {
        let name = model.rsplit('/').next().unwrap_or(model);
        self.provider
            .operations
            .get(&Extension::Embedding)
            .and_then(|op| op.preset.as_ref())
            .and_then(|preset| {
                preset
                    .model_embedding_dimensions
                    .get(&name.to_ascii_lowercase())
            })
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn embedding_identity(&self, connection: &w::Connection) -> Result<Option<String>> {
        if self.extension != Extension::Embedding {
            return Ok(None);
        }
        let version = self
            .embedding_space
            .as_deref()
            .unwrap_or(&self.package.revision);
        // The two original Rig spaces already have stored vectors under their connection fingerprint.
        let legacy = matches!((connection.plugin_id.as_str(), &self.route, version),
            ("openai", ProviderRoute::Rig(id), "openai-v1")
            | ("ene-openai", ProviderRoute::Rig(id), "ene-openai-v1") if id == "openai")
            || matches!((connection.plugin_id.as_str(), &self.route, version),
            ("sakura", ProviderRoute::Rig(id), "sakura-v1") if id == "sakura");
        let endpoint = self.endpoint.trim_end_matches('/');
        if legacy
            && endpoint == connection.endpoint.trim_end_matches('/')
            && self
                .provider
                .options
                .as_object()
                .is_none_or(serde_json::Map::is_empty)
        {
            return Ok(None);
        }
        Ok(Some(store::fingerprint(&(
            &connection.plugin_id,
            &connection.entrypoint,
            &self.route,
            endpoint,
            version,
            &self.provider.options,
        ))?))
    }
}

pub(crate) async fn resolve(
    db: &SqlitePool,
    connection: &w::Connection,
    role: Option<Role>,
) -> Result<ResolvedProvider> {
    if !connection.enabled {
        return Err(denied("provider disabled"));
    }
    let plugin: w::Plugin = store::get(&mut *db.acquire().await?, "plugin", &connection.plugin_id)
        .await?
        .filter(|p: &w::Plugin| p.enabled)
        .ok_or_else(|| missing("provider plugin disabled or missing"))?;
    let package = super::load_registered(db, &plugin)
        .await?
        .filter(|package| package.manifest.id == plugin.id)
        .ok_or_else(|| conflict("provider package changed"))?;
    let entry = package.entry(&connection.entrypoint)?;
    let provider = entry
        .provider
        .clone()
        .ok_or_else(|| invalid("entrypoint has no provider"))?;
    let declared = if provider.extensions.is_empty() {
        &entry.provides
    } else {
        &provider.extensions
    };
    let extension = match role {
        Some(role) if role != Role::Unspecified => declared
            .iter()
            .copied()
            .find(|kind| roles(*kind).contains(&role)),
        _ if declared.contains(&Extension::Llm) => Some(Extension::Llm),
        _ => declared.iter().copied().find(|kind| kind.serves_provider()),
    }
    .ok_or_else(|| invalid("provider does not support the requested modality"))?;
    let op = provider
        .operations
        .get(&extension)
        .cloned()
        .unwrap_or_default();
    let mut endpoint = check_endpoint(&connection.endpoint)?;
    if !provider
        .destinations
        .iter()
        .filter_map(|dest| check_endpoint(dest).ok())
        .any(|dest| dest.origin() == endpoint.origin())
    {
        return Err(denied(
            "connection endpoint is outside the plugin's declared destinations",
        ));
    }
    if let Some(path) = &op.path {
        endpoint.set_path(path);
    }
    Ok(ResolvedProvider {
        package,
        plugin,
        provider,
        extension,
        wasm_list: op.wasm_list || op.route == ProviderRoute::Wasm,
        route: op.route,
        endpoint: endpoint.to_string(),
        embedding_space: op.embedding_space,
    })
}
