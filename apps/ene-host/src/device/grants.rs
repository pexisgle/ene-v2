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

impl Grants {
    fn of(device: &super::Device) -> Self {
        Self {
            names: device.granted.clone(),
        }
    }
}

/// What a device declared when it last said hello: each capability's name and
/// schema. Kept apart from its grants, which a person may never have saved, so
/// the defaults stay defaults.
const DECLARED: &str = "device_declared";

/// A declaration as it is kept: each capability's name, and the schema it is
/// recognised by. What the capability says its arguments act on is folded into
/// that schema, because a record a database already holds is a pair of strings:
/// a capability whose subjects changed reads as re-declared.
pub(super) fn fingerprint(declared: &[w::Capability]) -> Vec<(String, String)> {
    declared
        .iter()
        .map(|capability| (capability.name.clone(), recognized_by(capability)))
        .collect()
}

/// The text a declaration is recognised by: its schema, then the subjects it
/// declares when it declares any, in the order it declares them.
fn recognized_by(capability: &w::Capability) -> String {
    if capability.subjects.is_empty() {
        return capability.schema_json.clone();
    }
    let subjects: Vec<String> = capability
        .subjects
        .iter()
        .map(|subject| format!("{}:{}", subject.argument, subject.kind.to_i32()))
        .collect();
    format!(
        "{}\nsubjects\n{}",
        capability.schema_json,
        subjects.join("\n")
    )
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

/// The grants the person saved for a device, or the defaults, which stay live
/// until the person saves something.
pub(super) async fn saved(actor: &Actor, id: &ClientId) -> Result<Vec<String>> {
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

/// What a device declared the last time it said hello, or nothing if this is
/// the first it is heard of.
pub(super) async fn declared(actor: &Actor, id: &ClientId) -> Result<Vec<(String, String)>> {
    let mut db = actor.db.acquire().await?;
    Ok(store::get(&mut db, DECLARED, id.as_str())
        .await?
        .unwrap_or_default())
}

/// Keeps what a device declared, so the next start can still tell a rewritten
/// plugin from one that was approved.
pub(super) async fn remember(actor: &mut Actor, id: &ClientId) -> Result<()> {
    let Some(device) = actor.devices.get(id) else {
        return Ok(());
    };
    let declared = fingerprint(&device.declared);
    let mut db = actor.db.acquire().await?;
    store::put(&mut db, DECLARED, id.as_str(), &declared).await?;
    Ok(())
}

async fn save(actor: &mut Actor, id: &str, grants: Grants) -> Result<()> {
    let mut db = actor.db.acquire().await?;
    store::put(&mut db, "device_grant", id, &grants).await?;
    Ok(())
}

/// The most capabilities one device may declare.
///
/// A desktop declares its body, its eyes, the tools of the work folder and the
/// tools of every plugin it runs at once: the bundled screen plugin alone adds
/// fourteen, on top of the five plugins' worth of body and folder tools. Past
/// the limit the whole declaration is refused, which would cost the device its
/// body and its folder over one plugin, so the headroom has to cover the tools
/// a person may install.
const MAX_CAPABILITIES: usize = 128;
/// The longest name or group a capability may have.
const MAX_NAME: usize = 100;
/// The largest schema a capability may carry, which is what a model is sent.
const MAX_SCHEMA: usize = 8000;
/// The most presets one capability may offer, and how long each may be.
const MAX_PRESETS: usize = 128;
/// The most subjects one capability may declare.
const MAX_SUBJECTS: usize = 8;

pub(super) fn validate(capabilities: &[w::Capability]) -> Result<()> {
    if capabilities.len() > MAX_CAPABILITIES {
        return Err(invalid("invalid capability declaration"));
    }
    let mut names = HashSet::new();
    let mut aliases = HashSet::new();
    for capability in capabilities {
        // Work sees every capability as a tool, so no two may share a name.
        let alias = tool_name(&capability.name);
        let schema = serde_json::from_str(&capability.schema_json)?;
        if capability.name.is_empty()
            || capability.name.len() > MAX_NAME
            || capability.presets.len() > MAX_PRESETS
            || capability
                .presets
                .iter()
                .any(|name| name.len() > MAX_PRESETS)
            || !names.insert(&capability.name)
            || capability.group.len() > MAX_NAME
            || !named_in_group(capability)
            || capability.schema_json.len() > MAX_SCHEMA
            || !tool_schema(&schema)
            || !declares_subjects(capability, &schema)
            || !aliases.insert(alias)
        {
            return Err(invalid("invalid capability declaration"));
        }
    }
    Ok(())
}

/// Whether every subject a capability declares names an argument of its own
/// schema and a kind the host knows. An approval rule only ever sees what is
/// declared here, so an argument the schema does not have would approve
/// something the call cannot carry, and a kind the host cannot read is one no
/// rule could match.
fn declares_subjects(capability: &w::Capability, schema: &serde_json::Value) -> bool {
    let properties = schema
        .get("properties")
        .and_then(serde_json::Value::as_object);
    capability.subjects.len() <= MAX_SUBJECTS
        && capability.subjects.iter().all(|subject| {
            !subject.argument.is_empty()
                && matches!(
                    subject.kind.as_known(),
                    Some(w::SubjectKind::Path | w::SubjectKind::Command | w::SubjectKind::Url)
                )
                && properties.is_some_and(|properties| properties.contains_key(&subject.argument))
        })
}

/// Whether the capability belongs to the group it asks to be granted with. One
/// switch grants a whole group, so a name outside it would be granted by a
/// switch that reads as covering something else.
fn named_in_group(capability: &w::Capability) -> bool {
    capability.group.is_empty()
        || capability
            .name
            .starts_with(&format!("{}.", capability.group))
}

/// Validates a device's declaration, saying in the log why it was refused: the
/// client only sees a refused connection, so the reason has to be written down
/// somewhere a person can find it.
pub(super) fn accept(device: &str, capabilities: &[w::Capability]) -> Result<()> {
    if let Err(error) = validate(capabilities) {
        tracing::warn!(
            device,
            count = capabilities.len(),
            %error,
            "refused a device capability declaration"
        );
        return Err(error);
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
    let grants = Grants::of(device);
    let wire = device.wire(id.as_str());
    save(actor, id.as_str(), grants).await?;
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

/// Forgets the grants a device holds for `groups`, in memory and on disk, so a
/// group whose declaration changed is granted again by the person.
pub(super) async fn forget(actor: &mut Actor, device: &str, groups: &[String]) -> Result<()> {
    let Some(entry) = actor.devices.get_mut(device) else {
        return Ok(());
    };
    let held = entry.granted.len();
    entry.granted.retain(|name| !groups.contains(name));
    if entry.granted.len() == held {
        return Ok(());
    }
    entry.refresh();
    let grants = Grants::of(entry);
    save(actor, device, grants).await
}

/// The group a plugin gives its own tool names, which is what a person grants
/// with one switch: `plugin.<id>.<tool>` belongs to `plugin.<id>`.
pub(super) fn group(name: &str) -> Option<String> {
    let rest = name.strip_prefix("plugin.")?;
    let end = rest.find('.')?;
    Some(name[.."plugin.".len() + end].to_owned())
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
fn a_capability_outside_the_group_it_is_granted_with_is_refused() {
    let named = |name: &str, group: &str| w::Capability {
        name: name.into(),
        group: group.into(),
        schema_json: "{}".into(),
        ..Default::default()
    };
    // One switch grants a group, so a name in it is granted with it; the
    // managed defaults name no group at all.
    assert!(validate(&[named("plugin.party.wave", "plugin.party")]).is_ok());
    assert!(validate(&[named("body.motion", "")]).is_ok());
    assert!(validate(&[named("plugin.party.wave", "plugin.other")]).is_err());
    assert!(
        validate(&[named("plugin.party", "plugin.party")]).is_err(),
        "a group alone is no tool of it"
    );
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

#[cfg(test)]
mod declaration_tests {
    use super::*;
    use anyhow::{Context as _, Result};

    fn capability(name: String) -> w::Capability {
        w::Capability {
            name,
            schema_json: "{}".into(),
            ..Default::default()
        }
    }

    /// The declaration a desktop makes with the bundled screen plugin on: what
    /// its body offers, its eyes, the tools of the work folder, and every tool
    /// the plugin offers on this desktop. It has to fit, or the whole device is
    /// refused and loses its body and folder over one plugin.
    #[test]
    fn a_desktop_running_the_screen_plugin_declares_what_the_host_accepts() -> Result<()> {
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/computer-use/plugin.json");
        let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
        // The server of this desktop: `windows` or `linux-x11`.
        let server = if cfg!(windows) { "cua" } else { "wayland" };
        let tools: Vec<&str> = manifest["mcp_servers"][server]["tools"]
            .as_object()
            .with_context(|| format!("the bundled plugin lists its tools for {server}"))?
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(tools.len(), if cfg!(windows) { 14 } else { 7 }, "{tools:?}");

        let mut capabilities: Vec<w::Capability> = [
            "body.motion",
            "body.expression",
            "body.look_at",
            "body.perch",
            "eye.watch",
            "work.read",
            "work.write",
            "work.edit",
            "work.grep",
            "work.find",
            "work.ls",
        ]
        .iter()
        .map(|name| capability((*name).to_owned()))
        .collect();
        capabilities.push(capability(if cfg!(windows) {
            "work.powershell".into()
        } else {
            "work.bash".into()
        }));
        for tool in &tools {
            capabilities.push(w::Capability {
                group: "plugin.computer-use".into(),
                ..capability(format!("plugin.computer-use.{tool}"))
            });
        }
        assert_eq!(
            capabilities.len(),
            12 + tools.len(),
            "the declaration this desktop makes"
        );
        validate(&capabilities)
    }

    /// The limit is the only loosened check: the count is what a desktop with
    /// plugins needs, and one past it is still refused.
    #[test]
    fn a_declaration_longer_than_the_limit_is_still_refused() {
        let many = |count: usize| -> Vec<w::Capability> {
            (0..count)
                .map(|index| capability(format!("plugin.party.tool{index}")))
                .collect()
        };
        assert!(validate(&many(MAX_CAPABILITIES)).is_ok());
        assert!(validate(&many(MAX_CAPABILITIES + 1)).is_err());
    }

    /// A refusal is written down, since the device only sees a closed
    /// connection.
    #[test]
    fn a_refused_declaration_is_reported_in_the_log() {
        let broken = [w::Capability {
            name: "body.look_at".into(),
            schema_json: "{\"type\":\"string\"}".into(),
            ..Default::default()
        }];
        assert!(accept("desk", &broken).is_err());
        assert!(accept("desk", &[capability("body.look_at".into())]).is_ok());
    }
}
