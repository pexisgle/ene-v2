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
struct Grants {
    names: Vec<String>,
}

/// What the local desktop of a host it started may do before the person
/// changes anything. Screen control is not here: it is a plugin to enable.
const MANAGED: [&str; 11] = [
    "body.motion",
    "body.expression",
    "body.look_at",
    "body.perch",
    "eye.watch",
    "work.read",
    "work.grep",
    "work.find",
    "work.ls",
    "work.write",
    "work.edit",
];

/// The grants the person saved for a device, or the defaults.
pub(super) async fn load(actor: &Actor, id: &ClientId) -> Result<Vec<String>> {
    let mut db = actor.db.acquire().await?;
    if let Some(grants) = store::get::<Grants>(&mut db, "device_grant", id.as_str()).await? {
        return Ok(grants.names);
    }
    let mut names = actor.device_grants.clone();
    if actor.managed_device.as_ref() == Some(id) {
        names.extend(MANAGED.map(str::to_owned));
    }
    Ok(names)
}

pub(super) fn validate(capabilities: &[w::Capability]) -> Result<()> {
    if capabilities.len() > 32 {
        return Err(invalid("invalid capability declaration"));
    }
    let mut names = HashSet::new();
    let mut aliases = HashSet::new();
    for capability in capabilities {
        // Work sees every capability as a tool, so no two may share a name.
        let alias = tool_name(&capability.name);
        if capability.name.is_empty()
            || capability.name.len() > 100
            || capability.presets.len() > 128
            || capability.presets.iter().any(|name| name.len() > 128)
            || !names.insert(&capability.name)
            || capability.group.len() > 100
            || capability.schema_json.len() > 8000
            || !tool_schema(&serde_json::from_str(&capability.schema_json)?)
            || !aliases.insert(alias)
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

pub(crate) async fn set(actor: &mut Actor, request: w::CapabilityGrant) -> Result<w::Device> {
    let id = ClientId::try_from(request.device_id)?;
    let device = actor
        .devices
        .get_mut(&id)
        .ok_or_else(|| missing("the device is not connected"))?;
    if request.granted && !device.declared.iter().any(|c| key(c) == request.name) {
        return Err(invalid("capability is not declared by this device"));
    }
    device.granted.retain(|name| *name != request.name);
    if request.granted {
        device.granted.push(request.name);
    }
    device.refresh();
    let grants = Grants {
        names: device.granted.clone(),
    };
    let wire = device.wire(id.as_str());
    let mut db = actor.db.acquire().await?;
    store::put(&mut db, "device_grant", id.as_str(), &grants).await?;
    drop(db);
    super::retire(actor, id.as_str());
    actor.announce_snapshot().await?;
    Ok(wire)
}

/// What a grant names for a capability: its group, or the name alone.
pub(crate) fn key(capability: &w::Capability) -> &str {
    if capability.group.is_empty() {
        &capability.name
    } else {
        &capability.group
    }
}

/// The dialogue tool name of a capability the dialogue model may call.
pub(crate) fn dialogue_tool(capability: &w::Capability) -> Option<String> {
    capability.dialogue.then(|| tool_name(&capability.name))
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
        dialogue: true,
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
