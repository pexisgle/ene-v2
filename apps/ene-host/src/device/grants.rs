use crate::{
    actor::Actor,
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_domain::ClientId;
use ene_rpc as w;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Deserialize, Serialize)]
pub(super) struct Grants {
    revision: i64,
    names: Vec<String>,
}

pub(super) fn validate(capabilities: &[w::Capability]) -> Result<()> {
    let mut names = HashSet::new();
    let mut aliases = HashSet::new();
    for capability in capabilities {
        let alias = if capability.tool_name.is_empty() {
            tool_name(&capability.name)
        } else {
            capability.tool_name.clone()
        };
        let tools_exposed = capability.name.starts_with("body.")
            || (capability.name.starts_with("eye.") && !capability.tool_name.is_empty());
        if capability.name.is_empty()
            || capability.name.len() > 100
            || capability.presets.len() > 128
            || capability.presets.iter().any(|name| name.len() > 128)
            || !names.insert(&capability.name)
            || capability.schema_json.len() > 8000
            || !serde_json::from_str::<serde_json::Value>(&capability.schema_json)?.is_object()
            || capability.output_schema_json.len() > 8000
            || (!capability.output_schema_json.is_empty()
                && !serde_json::from_str::<serde_json::Value>(&capability.output_schema_json)?
                    .is_object())
            || (tools_exposed && !aliases.insert(alias.clone()))
            || (!capability.tool_name.is_empty()
                && (!tools_exposed
                    || alias.len() > 64
                    || !alias.starts_with("device_")
                    || !alias
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')))
        {
            return Err(invalid("invalid capability declaration"));
        }
    }
    Ok(())
}

pub(super) fn apply(
    device: &mut w::Device,
    grants: Option<&Grants>,
    defaults: &[String],
    managed: bool,
) {
    let names = grants.map_or(defaults, |grants| &grants.names);
    device.grants_revision = grants.map_or(0, |grants| grants.revision);
    device.capabilities = device
        .declared_capabilities
        .iter()
        .filter(|capability| {
            names.contains(&capability.name)
                || (grants.is_none()
                    && managed
                    && matches!(
                        capability.name.as_str(),
                        "body.motion"
                            | "body.expression"
                            | "body.look_at"
                            | "body.perch"
                            | "eye.watch"
                            | "desktop.input"
                            | "work.read"
                            | "work.grep"
                            | "work.find"
                            | "work.ls"
                            | "work.write"
                            | "work.edit"
                    ))
        })
        .cloned()
        .collect();
    device.granted_names = if grants.is_some() {
        names.to_vec()
    } else {
        device
            .capabilities
            .iter()
            .map(|capability| capability.name.clone())
            .collect()
    };
}

pub(super) fn update(actor: &mut Actor, id: ClientId, device: &w::Device) {
    if let Some(previous) = actor.devices.insert(id, device.clone())
        && previous.capabilities != device.capabilities
    {
        actor
            .device_ops
            .retain(|_, pending| pending.operation.device_id != device.id);
        actor
            .approvals
            .retain(|_, pending| pending.card.device_id != device.id);
    }
}

pub(crate) async fn set(
    actor: &mut Actor,
    mut request: w::DeviceCapabilityChange,
) -> Result<w::Device> {
    let key = store::key(request.mutation.as_option())?;
    let hash = store::fingerprint(&("set_device_capabilities", &request))?;
    let mut tx = actor.db.begin().await?;
    if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
        return Ok(saved);
    }
    let id = ClientId::try_from(request.device_id)?;
    let mut device = actor
        .devices
        .get(&id)
        .cloned()
        .ok_or_else(|| missing("device not registered"))?;
    request.names.sort_unstable();
    request.names.dedup();
    if !request.names.iter().all(|name| {
        device.granted_names.contains(name)
            || device
                .declared_capabilities
                .iter()
                .any(|capability| capability.name == *name)
    }) {
        return Err(invalid("capability is not declared by this device"));
    }
    let grants = Grants {
        revision: key.revision + 1,
        names: request.names,
    };
    store::put(&mut tx, "device_grant", id.as_str(), key.revision, &grants).await?;
    apply(&mut device, Some(&grants), &[], false);
    store::acknowledge(&mut tx, &key.request_key, &hash, &device).await?;
    tx.commit().await?;
    update(actor, id, &device);
    actor.observations.retain(|companion, _| {
        actor
            .activations
            .get(companion.as_str())
            .is_none_or(|active| active.device_id != device.id)
    });
    actor.announce_snapshot().await?;
    Ok(device)
}

pub(crate) fn tool_name(name: &str) -> String {
    let suffix = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>();
    if suffix.len() <= 57 {
        format!("device_{suffix}")
    } else {
        use sha2::{Digest as _, Sha256};
        let digest = hex::encode(Sha256::digest(name));
        format!("device_{}_{}", &suffix[..40], &digest[..16])
    }
}
