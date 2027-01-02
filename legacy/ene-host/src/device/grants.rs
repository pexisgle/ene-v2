//! What a device may do: the capabilities it declared, and the switches a person
//! moved for them.

use crate::{
    actor::Actor,
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_core::id::ClientId;
use ene_rpc as w;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// The [`fingerprint`] of every capability a device declared so far, by name.
/// One it stopped declaring stays: a plugin that was only paused comes back as
/// what the person allowed.
#[derive(Default, Deserialize, Serialize)]
struct Declared(BTreeMap<String, String>);

impl store::Record for Declared {
    const KIND: &'static str = "device_declared";
}

/// The switches a person moved on a device, by grant key. A key they never moved
/// keeps its default, also when it is declared later.
#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Decided(BTreeMap<String, bool>);

impl Decided {
    pub(super) fn get(&self, grant: &str) -> Option<bool> {
        self.0.get(grant).copied()
    }
}

impl store::Record for Decided {
    const KIND: &'static str = "device_grant";
}

/// Everything an approval of one capability relied on, as one digest.
pub(super) fn fingerprint(capability: &w::Capability) -> Result<String> {
    store::fingerprint(&(
        &capability.schema_json,
        &capability.subjects,
        capability.read_only,
        &capability.group,
    ))
}

pub(super) async fn decisions(actor: &Actor, id: &ClientId) -> Result<Decided> {
    let mut db = actor.db.acquire().await?;
    Ok(store::get(&mut db, id.as_str()).await?.unwrap_or_default())
}

/// What devices may use before the person changes anything, as the host was
/// started with it.
#[derive(Default)]
pub(crate) struct Defaults {
    /// The grant keys every device has.
    pub names: Vec<String>,
    /// The device of the desktop that started this host, which has what it
    /// declares.
    pub desktop: Option<ClientId>,
}

impl Defaults {
    /// The grant keys of one device that declares these capabilities.
    pub(super) fn of(&self, id: &ClientId, declared: &[w::Capability]) -> Vec<String> {
        let mut names = self.names.clone();
        if self.desktop.as_ref() == Some(id) {
            names.extend(
                declared
                    .iter()
                    .filter(|capability| manageable(capability))
                    .map(|capability| key(capability).to_owned()),
            );
        }
        names
    }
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

/// Compares what a device declares with what it last declared under the same
/// names. A capability declared differently, such as the tool of an edited plugin,
/// is another receiver now: its allows, its group's switch and its cards go, and a
/// call it was offered but had not started stops. A switch of its own stays, since
/// that is what the person decided on.
pub(super) async fn recognize(actor: &mut Actor, id: &ClientId) -> Result<()> {
    let Some(device) = actor.devices.get_mut(id) else {
        return Ok(());
    };
    let mut known: Declared = store::get(&mut *actor.db.acquire().await?, id.as_str())
        .await?
        .unwrap_or_default();
    let mut changed = Vec::new();
    for capability in &device.declared {
        let now = fingerprint(capability)?;
        let before = known.0.insert(capability.name.clone(), now.clone());
        if before.is_some_and(|before| before != now) {
            changed.push(capability.name.clone());
            if !capability.group.is_empty() {
                device.decisions.0.insert(capability.group.clone(), false);
            }
        }
    }
    if !changed.is_empty() {
        device.refresh();
        store::put(
            &mut *actor.db.acquire().await?,
            id.as_str(),
            &device.decisions,
        )
        .await?;
        actor
            .operations
            .stop(&actor.devices, "The capability changed.", |offered| {
                offered.device == id.as_str()
                    && !offered.started
                    && changed.contains(&offered.operation.capability)
            });
        crate::approval::revoke_capabilities(actor, id.as_str(), &changed).await?;
    }
    // Kept last: a host that stops before this withdraws again at the next hello.
    store::put(&mut *actor.db.acquire().await?, id.as_str(), &known).await
}

/// Takes a declaration whole or not at all. A refusal is logged: the client only
/// sees a closed connection.
pub(super) fn accept(device: &str, capabilities: &[w::Capability]) -> Result<()> {
    let names: HashSet<_> = capabilities.iter().map(|known| &known.name).collect();
    if capabilities.len() > w::DeviceHello::MAX_CAPABILITIES
        || names.len() < capabilities.len()
        || !capabilities.iter().all(w::Capability::is_valid)
    {
        tracing::warn!(
            device,
            count = capabilities.len(),
            "refused a device capability declaration"
        );
        return Err(invalid("invalid capability declaration"));
    }
    Ok(())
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
    let mut decided = device.decisions.clone();
    decided.0.insert(request.name, request.granted);
    // A switch that could not be kept must not work until the next start.
    store::put(&mut *actor.db.acquire().await?, id.as_str(), &decided).await?;
    device.decisions = decided;
    device.refresh();
    let wire = device.wire(id.as_str());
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

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(name: &str, schema: &str) -> w::Capability {
        w::Capability {
            name: name.into(),
            schema_json: schema.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_declaration_is_taken_whole_or_not_at_all() {
        let many = |count: usize| -> Vec<w::Capability> {
            (0..count)
                .map(|index| declared(&format!("plugin.party.tool{index}"), "{}"))
                .collect()
        };
        assert!(accept("desk", &many(w::DeviceHello::MAX_CAPABILITIES)).is_ok());
        assert!(accept("desk", &many(w::DeviceHello::MAX_CAPABILITIES + 1)).is_err());
        let fine = declared("body.motion", "{}");
        assert!(accept("desk", &[fine.clone(), fine.clone()]).is_err());
        let broken = declared("body.look_at", r#"{"type":"string"}"#);
        assert!(accept("desk", &[fine, broken]).is_err());
    }
}
