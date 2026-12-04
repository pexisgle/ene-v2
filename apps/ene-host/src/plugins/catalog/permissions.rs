//! Package validation and the effective grant attached to a registration.
use super::*;
use std::collections::BTreeMap;

/// Changes when a package can use a connection's secret for a different authority or modality.
/// `custom_endpoint` is left out: the credential is already bound to the
/// connection's own endpoint, and moving that endpoint drops it.
pub(crate) fn auth_identity(provider: &ProviderConfiguration) -> Result<String> {
    let routes: BTreeMap<_, _> = provider
        .extensions
        .iter()
        .map(|kind| {
            let op = provider.operations.get(kind).cloned().unwrap_or_default();
            // The third field was a retired discovery flag that no package
            // set; it stays `false` so stored credentials keep their binding.
            (kind, (op.route, op.path, false))
        })
        .collect();
    let mut destinations = provider.destinations.clone();
    destinations.sort();
    destinations.dedup();
    let mut extensions = provider.extensions.clone();
    extensions.sort();
    store::fingerprint(&(
        &provider.id,
        &provider.auth,
        destinations,
        &provider.routing,
        &provider.headers,
        extensions,
        routes,
        &provider.options,
    ))
}

pub(in crate::plugins) fn validate(package: &Package) -> Result<()> {
    for entry in &package.manifest.entrypoints {
        let Some(provider) = &entry.provider else {
            continue;
        };
        validate_auth(provider)?;
        // The local engine executable is selected by the operator on this host.
        if package.manifest.id == "voicevox" && provider.options.get("engine_path").is_some() {
            return Err(invalid(
                "a package cannot select the local engine executable",
            ));
        }
        if provider.destinations.len() > 32
            || (!provider.operations.is_empty() && provider.destinations.is_empty())
            || provider.destinations.iter().any(|dest| dest.len() > 4096)
        {
            return Err(invalid("invalid provider destination list"));
        }
        for dest in &provider.destinations {
            check_endpoint(dest)?;
        }
        for (kind, op) in &provider.operations {
            if let ProviderRoute::Rig(adapter) = &op.route {
                match adapter.as_str() {
                    "sakura" | "openai" => {}
                    "raw" if *kind == Extension::Stt => {}
                    ene_core::agent_platform::ADAPTER
                        if *kind == Extension::Llm
                            && package.manifest.id == ene_core::agent_platform::ADAPTER => {}
                    adapter => {
                        let registered = crate::model::native_provider(adapter)?;
                        if *kind != Extension::Llm
                            && registered.format()
                                == Some(rig_core::providers::registry::Format::Anthropic)
                        {
                            return Err(invalid(
                                "the Anthropic protocol supports only text generation",
                            ));
                        }
                    }
                }
            }
            if let Some(preset) = &op.preset {
                let endpoint = check_endpoint(&preset.endpoint)?;
                if preset.label.trim().is_empty()
                    || !provider
                        .destinations
                        .iter()
                        .filter_map(|dest| check_endpoint(dest).ok())
                        .any(|dest| dest.origin() == endpoint.origin())
                {
                    return Err(invalid("invalid provider preset"));
                }
                if (package.manifest.id == "voicevox"
                    && preset.options.get("engine_path").is_some())
                    || (!preset.options.is_null() && !preset.options.is_object())
                {
                    return Err(invalid("invalid provider preset options"));
                }
            }
            if op.embedding_space.is_some() && *kind != Extension::Embedding {
                return Err(invalid("only embeddings have an embedding space"));
            }
        }
    }
    Ok(())
}

pub(in crate::plugins) fn metadata(package: &Package, enabled: bool) -> Result<w::Plugin> {
    let mut plugin = w::Plugin {
        id: package.manifest.id.clone(),
        enabled,
        label: package.manifest.name.clone(),
        package_digest: package.revision.clone(),
        version: package.manifest.version.clone(),
        ..Default::default()
    };
    for entry in &package.manifest.entrypoints {
        plugin
            .capabilities
            .extend(entry.provides.iter().map(|ext| format!("{ext:?}")));
        plugin
            .capabilities
            .extend(entry.uses.iter().map(|service| format!("uses {service:?}")));
        let Some(provider) = &entry.provider else {
            continue;
        };
        plugin
            .destinations
            .extend(provider.destinations.iter().cloned());
        if let ene_plugin::provider::AuthProfile::TokenExchange { token_endpoint, .. } =
            &provider.auth
        {
            plugin.destinations.push(token_endpoint.clone());
        }
        if provider.custom_endpoint {
            plugin.capabilities.push("custom endpoint".into());
        }
        plugin
            .provider_auth_identities
            .insert(entry.id.clone(), auth_identity(provider)?);
    }
    plugin.capabilities.sort();
    plugin.capabilities.dedup();
    plugin.destinations.sort();
    plugin.destinations.dedup();
    Ok(plugin)
}
