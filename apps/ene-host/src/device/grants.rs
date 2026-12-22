use crate::{
    actor::Actor,
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_core::id::ClientId;
use ene_rpc as w;
use std::collections::{BTreeMap, HashSet};

/// What a device declared when it last said hello, as [`fingerprint`] keeps it.
const DECLARED: &str = "device_declared";

/// The switches a person moved on a device, by grant key. A key they never moved
/// keeps its default, also when it is declared later.
const DECIDED: &str = "device_grant";

/// A declaration as it is kept: each capability's name, and what it is
/// recognised by.
pub(super) fn fingerprint(declared: &[w::Capability]) -> Vec<(String, String)> {
    declared
        .iter()
        .map(|capability| (capability.name.clone(), recognized_by(capability)))
        .collect()
}

/// Everything an approval of one capability relied on. One JSON array rather than
/// joined text, so no field can run into another and pass an edited capability
/// off as the approved one.
fn recognized_by(capability: &w::Capability) -> String {
    let subjects: Vec<(&str, i32)> = capability
        .subjects
        .iter()
        .map(|subject| (subject.argument.as_str(), subject.kind.to_i32()))
        .collect();
    serde_json::json!([
        capability.schema_json,
        subjects,
        capability.read_only,
        capability.group
    ])
    .to_string()
}

pub(super) async fn decisions(actor: &Actor, id: &ClientId) -> Result<BTreeMap<String, bool>> {
    let mut db = actor.db.acquire().await?;
    Ok(store::get(&mut db, DECIDED, id.as_str())
        .await?
        .unwrap_or_default())
}

/// The grant keys a device has before the person changes anything: the list this
/// host was started with, and what the desktop that started it declares.
pub(super) fn defaults(actor: &Actor, id: &ClientId, declared: &[w::Capability]) -> Vec<String> {
    let mut names = actor.device_grants.clone();
    if actor.managed_device.as_ref() == Some(id) {
        names.extend(
            declared
                .iter()
                .filter(|capability| manageable(capability))
                .map(|capability| key(capability).to_owned()),
        );
    }
    names
}

/// Whether a desktop may grant itself a capability: never one of a group, whose
/// switch covers more than the capability, and never one that runs a command.
fn manageable(capability: &w::Capability) -> bool {
    capability.default_granted
        && capability.group.is_empty()
        && !capability
            .subjects
            .iter()
            .any(|subject| subject.kind.as_known() == Some(w::SubjectKind::Command))
}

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

async fn save(actor: &mut Actor, id: &str, decided: &BTreeMap<String, bool>) -> Result<()> {
    let mut db = actor.db.acquire().await?;
    store::put(&mut db, DECIDED, id, decided).await?;
    Ok(())
}

/// The most capabilities one device may declare. Past it the whole declaration is
/// refused, body and folder included, so it leaves room for installed plugins.
const MAX_CAPABILITIES: usize = 128;
/// The longest name, group, title or source a capability may have.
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
    for capability in capabilities {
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
            || capability.title.len() > MAX_NAME
            || capability.source.len() > MAX_NAME
            || !named_in_group(capability)
            || capability.schema_json.len() > MAX_SCHEMA
            || !tool_schema(&schema)
            || !declares_subjects(capability, &schema)
        {
            return Err(invalid("invalid capability declaration"));
        }
    }
    Ok(())
}

/// Whether every subject names an argument of the capability's schema and a kind
/// the host knows: a rule sees nothing else of the call.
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

/// Whether the capability is named after the group it is granted with, so no
/// switch grants something it does not read as covering.
fn named_in_group(capability: &w::Capability) -> bool {
    capability.group.is_empty()
        || capability
            .name
            .starts_with(&format!("{}.", capability.group))
}

/// Validates a declaration and logs a refusal: the client only sees a closed
/// connection.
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
    device.decisions.insert(request.name, request.granted);
    device.refresh();
    let wire = device.wire(id.as_str());
    let decided = device.decisions.clone();
    save(actor, id.as_str(), &decided).await?;
    super::retire(actor, id.as_str());
    actor.announce_snapshot().await?;
    Ok(wire)
}

/// The switch a capability is granted with: its group's, or its own.
pub(crate) fn key(capability: &w::Capability) -> &str {
    if capability.group.is_empty() {
        &capability.name
    } else {
        &capability.group
    }
}

/// Switches off the groups whose tools changed, so the person grants them again.
/// A capability with a switch of its own keeps it: that is what they decided on.
pub(super) async fn forget(actor: &mut Actor, device: &str, changed: &[String]) -> Result<()> {
    let Some(entry) = actor.devices.get_mut(device) else {
        return Ok(());
    };
    let mut groups: Vec<String> = Vec::new();
    for grant in entry.grant_keys() {
        let covered = changed
            .iter()
            .any(|name| name != grant && ene_core::policy::receiver_covered(grant, name));
        if covered && entry.granted_key(grant) && !groups.iter().any(|seen| seen == grant) {
            groups.push(grant.to_owned());
        }
    }
    if groups.is_empty() {
        return Ok(());
    }
    for group in groups {
        entry.decisions.insert(group, false);
    }
    entry.refresh();
    let decided = entry.decisions.clone();
    save(actor, device, &decided).await
}

#[cfg(test)]
mod validate_tests {
    use super::*;

    fn named(name: &str, group: &str) -> w::Capability {
        w::Capability {
            name: name.into(),
            group: group.into(),
            schema_json: "{}".into(),
            ..Default::default()
        }
    }

    /// One switch grants a group, so a name outside it is refused; and a schema
    /// providers reject is refused at hello, never sent to a model.
    #[test]
    fn a_declaration_names_a_tool_of_its_group_and_a_plain_schema() {
        assert!(validate(&[named("plugin.party.wave", "plugin.party")]).is_ok());
        assert!(validate(&[named("body.motion", "")]).is_ok());
        assert!(validate(&[named("plugin.party.wave", "plugin.other")]).is_err());
        assert!(
            validate(&[named("plugin.party", "plugin.party")]).is_err(),
            "a group alone is no tool of it"
        );
        let with = |schema: serde_json::Value| w::Capability {
            schema_json: schema.to_string(),
            ..named("body.look_at", "")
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
        // What it perceives by itself, which is granted like any other
        // capability but is no tool.
        capabilities.push(w::Capability {
            sense: true,
            schema_json: "{\"type\":\"object\"}".into(),
            ..capability("eye.sense".into())
        });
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
