use crate::{
    actor::Actor,
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_core::id::ClientId;
use ene_rpc as w;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Deserialize, Serialize)]
pub(super) struct Grants {
    revision: i64,
    names: Vec<String>,
}

pub(super) fn validate(capabilities: &[w::Capability]) -> Result<()> {
    if capabilities.len() > 32 {
        return Err(invalid("invalid capability declaration"));
    }
    let mut names = HashSet::new();
    let mut aliases = HashSet::new();
    for capability in capabilities {
        let alias = dialogue_tool(capability);
        if capability.name.is_empty()
            || capability.name.len() > 100
            || capability.presets.len() > 128
            || capability.presets.iter().any(|name| name.len() > 128)
            || !names.insert(&capability.name)
            || capability.schema_json.len() > 8000
            || !tool_schema(&serde_json::from_str(&capability.schema_json)?)
            || alias.is_some_and(|name| !aliases.insert(name))
        {
            return Err(invalid("invalid capability declaration"));
        }
    }
    Ok(())
}

/// Whether `schema` can be a model tool's parameters as is. Providers such as
/// OpenAI reject a whole request whose tool schema is not a plain object at
/// the top, so a capability that breaks this would silence every reply.
fn tool_schema(schema: &serde_json::Value) -> bool {
    schema.as_object().is_some_and(|object| {
        object
            .get("type")
            .is_none_or(|kind| kind.as_str() == Some("object"))
            && ["anyOf", "oneOf", "allOf", "enum", "const", "not"]
                .iter()
                .all(|key| !object.contains_key(*key))
    })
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

pub(super) async fn update(
    actor: &mut Actor,
    id: ClientId,
    device: w::Device,
) -> Result<w::Device> {
    if let Some(previous) = actor.devices.insert(id, device.clone())
        && previous.capabilities != device.capabilities
    {
        actor
            .device_ops
            .retain(|_, pending| pending.operation.device_id != device.id);
        actor
            .approvals
            .pending
            .retain(|_, pending| pending.card.device_id != device.id);
    }
    actor.observations.retain(|companion, _| {
        actor
            .activations
            .get(companion.as_str())
            .is_none_or(|active| active.device_id != device.id)
    });
    actor.announce_snapshot().await?;
    Ok(device)
}

pub(crate) async fn set(
    actor: &mut Actor,
    mut request: w::DeviceCapabilityChange,
) -> Result<w::Device> {
    let mut tx = actor.db.begin().await?;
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
    let previous: Option<Grants> = store::get(&mut tx, "device_grant", id.as_str()).await?;
    let grants = Grants {
        revision: previous.map_or(0, |grants| grants.revision) + 1,
        names: request.names,
    };
    store::put(&mut tx, "device_grant", id.as_str(), &grants).await?;
    apply(&mut device, Some(&grants), &[], false);
    tx.commit().await?;
    update(actor, id, device).await
}

/// The dialogue tool name of a body capability, which the model calls directly.
pub(crate) fn dialogue_tool(capability: &w::Capability) -> Option<String> {
    capability
        .name
        .starts_with("body.")
        .then(|| tool_name(&capability.name))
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

#[cfg(test)]
#[test]
fn body_capabilities_with_the_same_tool_name_are_rejected() {
    let motion = w::Capability {
        name: "body.look_at".into(),
        schema_json: "{}".into(),
        ..Default::default()
    };
    let shadow = w::Capability {
        name: "body.look-at".into(),
        ..motion.clone()
    };
    assert!(validate(&[motion, shadow]).is_err());
}

#[cfg(test)]
#[test]
fn capability_schemas_must_be_plain_objects_at_the_top() {
    let with = |schema: serde_json::Value| w::Capability {
        name: "body.look_at".into(),
        schema_json: schema.to_string(),
        ..Default::default()
    };
    assert!(validate(&[with(serde_json::json!({"type": "object"}))]).is_ok());
    for schema in [
        serde_json::json!({"type": "object", "anyOf": [{"required": ["reset"]}]}),
        serde_json::json!({"type": "object", "oneOf": []}),
        serde_json::json!({"type": "string"}),
        serde_json::json!([]),
    ] {
        assert!(validate(&[with(schema)]).is_err());
    }
}
