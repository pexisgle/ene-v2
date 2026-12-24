//! Devices on their one connection: who is reachable, what each may do, and which
//! companion is on which.

pub(crate) mod calls;
mod frame;
pub(crate) mod grants;
pub(crate) mod link;
pub(crate) mod operations;
pub(crate) mod perception;

use crate::{
    actor::Actor,
    error::{conflict, invalid, missing},
    store,
};
use anyhow::{Context, Result};
use ene_core::id::{ClientId, CompanionId};
use ene_rpc::{self as w, device::GRACE, host_message::Payload as Send};
use std::collections::{HashMap, HashSet};
use tokio::{sync::mpsc, time::Instant};

/// Every device the host can reach, by its id.
pub(crate) type Devices = HashMap<ClientId, Device>;

/// A device the host can reach, or one reconnecting within [`GRACE`].
pub(crate) struct Device {
    label: String,
    declared: Vec<w::Capability>,
    /// The switches the person moved, by grant key.
    decisions: grants::Decided,
    /// The grant keys granted before they do, see [`grants::Defaults`].
    defaults: Vec<String>,
    /// The declared capabilities the person granted: what companions may use.
    pub capabilities: Vec<w::Capability>,
    link: Option<Link>,
    offline: Instant,
}

struct Link {
    number: u64,
    sender: mpsc::UnboundedSender<w::HostMessage>,
}

impl Device {
    fn refresh(&mut self) {
        self.capabilities = self
            .declared
            .iter()
            .filter(|capability| self.granted(capability))
            .cloned()
            .collect();
    }

    fn granted(&self, capability: &w::Capability) -> bool {
        let grant = grants::key(capability);
        self.decisions
            .get(grant)
            .unwrap_or_else(|| self.defaults.iter().any(|name| name == grant))
    }

    pub(crate) fn connected(&self) -> bool {
        self.link.is_some()
    }

    /// The granted capability of this name.
    fn capability(&self, name: &str) -> Option<&w::Capability> {
        self.capabilities.iter().find(|entry| entry.name == name)
    }

    fn offers(&self, capability: &str) -> bool {
        self.capability(capability).is_some()
    }

    /// The granted capabilities a call may name; nothing calls a sense.
    pub(crate) fn callable(&self) -> impl Iterator<Item = &w::Capability> {
        self.capabilities
            .iter()
            .filter(|capability| !capability.sense)
    }

    /// Whether this device perceives something by itself.
    pub(crate) fn senses(&self) -> bool {
        self.capabilities.iter().any(|capability| capability.sense)
    }

    pub(crate) fn wire(&self, id: &str) -> w::Device {
        w::Device {
            id: id.into(),
            label: self.label.clone(),
            capabilities: self
                .declared
                .iter()
                .map(|capability| w::DeviceCapability {
                    capability: Some(capability.clone()).into(),
                    granted: self.granted(capability),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn send(&self, payload: Send) {
        if let Some(link) = &self.link {
            let _closed = link.sender.send(w::HostMessage {
                payload: Some(payload),
                ..Default::default()
            });
        }
    }
}

/// Sends `device` a message, when it is connected.
fn tell(devices: &Devices, device: &str, payload: Send) {
    if let Some(entry) = devices.get(device) {
        entry.send(payload);
    }
}

/// Takes one message of the connection `number`, and answers the device it is
/// from. `named` is the device the connection said hello as.
async fn receive(
    actor: &mut Actor,
    number: u64,
    sender: mpsc::UnboundedSender<w::HostMessage>,
    named: Option<String>,
    message: w::DeviceMessage,
) -> Result<String> {
    use w::device_message::Payload as P;
    let payload = message.payload.context("empty device message")?;
    if let P::Hello(hello) = payload {
        if named.as_ref().is_some_and(|name| *name != hello.id) {
            return Err(invalid("a connection serves one device"));
        }
        return self::hello(actor, number, sender, *hello).await;
    }
    let device = named.ok_or_else(|| invalid("the device must say hello first"))?;
    let current = actor
        .devices
        .get(device.as_str())
        .and_then(|entry| entry.link.as_ref())
        .is_some_and(|link| link.number == number);
    if !current {
        return Err(conflict("a newer connection serves this device"));
    }
    match payload {
        P::Claim(claim) => actor.operations.claim(&actor.devices, &device, &claim.id)?,
        P::Result(result) => actor.operations.finish(&device, *result)?,
        P::Perception(perception) => perception::perception(actor, &device, *perception).await?,
        P::Touch(touch) => perception::touch(actor, &device, &touch).await?,
        P::Ping(_) | P::Hello(_) => {}
    }
    Ok(device)
}

pub(crate) async fn hello(
    actor: &mut Actor,
    number: u64,
    sender: mpsc::UnboundedSender<w::HostMessage>,
    hello: w::DeviceHello,
) -> Result<String> {
    let id = ClientId::try_from(hello.id).map_err(|_| invalid("invalid device identifier"))?;
    if hello.label.len() > 256 || hello.unfinished.len() > 64 {
        return Err(invalid("invalid device declaration"));
    }
    grants::accept(id.as_str(), &hello.capabilities)?;
    let link = actor
        .devices
        .get(&id)
        .and_then(|device| device.link.as_ref());
    if link.is_some_and(|link| link.number > number) {
        return Err(conflict("a newer connection serves this device"));
    }
    let fresh = link.is_none_or(|link| link.number != number);
    let mut device = Device {
        label: hello.label,
        decisions: grants::decisions(actor, &id).await?,
        defaults: actor.grants.of(&id, &hello.capabilities),
        declared: hello.capabilities,
        capabilities: Vec::new(),
        link: Some(Link { number, sender }),
        offline: Instant::now(),
    };
    device.refresh();
    actor.devices.insert(id.clone(), device);
    grants::recognize(actor, &id).await?;
    retire(actor, id.as_str());
    if fresh {
        actor
            .operations
            .resume(&actor.devices, id.as_str(), &hello.unfinished);
        perception::push_watch(actor, id.as_str()).await?;
    }
    let mut db = actor.db.acquire().await?;
    let companions: Vec<w::Companion> = store::list(&mut db).await?;
    drop(db);
    // A companion that was nowhere yet, or whose device is gone, comes along. One
    // the person put away stays away.
    for companion in companions {
        let active = actor.activations.get(companion.id.as_str());
        let homeless = active.is_none_or(|active| {
            !active.device_id.is_empty() && !actor.devices.contains_key(active.device_id.as_str())
        });
        if homeless {
            assign(actor, &companion.id, id.as_str()).await?;
        }
    }
    actor.announce_snapshot().await?;
    Ok(id.as_str().to_owned())
}

/// Stops what a device can no longer do: the operations and the cards of a
/// capability it stopped declaring or the person stopped granting, and what it
/// showed when it no longer has an eye.
fn retire(actor: &mut Actor, device: &str) {
    let Some(entry) = actor.devices.get(device) else {
        return;
    };
    let gone = |capability: &str| !entry.offers(capability);
    actor.operations.stop(
        &actor.devices,
        "The capability is no longer available.",
        |offered| offered.device == device && gone(&offered.operation.capability),
    );
    let receiver = calls::receiver(device);
    actor
        .approvals
        .refuse(|card| card.receiver == receiver && gone(&card.operation));
    if !entry.senses() {
        actor.observations.remove(device);
    }
}

pub(crate) fn disconnect(actor: &mut Actor, device: &str, number: u64) {
    let Some(entry) = actor.devices.get_mut(device) else {
        return;
    };
    if entry.link.as_ref().is_none_or(|link| link.number != number) {
        return;
    }
    entry.link = None;
    entry.offline = Instant::now();
    actor.observations.remove(device);
    actor
        .operations
        .stop(&actor.devices, "The device disconnected.", |offered| {
            offered.device == device && offered.immediate
        });
}

/// Retires the devices whose grace ran out, and the operations that can no longer
/// finish.
pub(crate) async fn expire(actor: &mut Actor) -> Result<()> {
    let gone: HashSet<ClientId> = actor
        .devices
        .extract_if(|_, device| !device.connected() && device.offline.elapsed() >= GRACE)
        .map(|(id, _)| id)
        .collect();
    for device in &gone {
        let receiver = calls::receiver(device.as_str());
        actor.approvals.refuse(|card| card.receiver == receiver);
    }
    actor
        .operations
        .stop(&actor.devices, "The device did not reconnect.", |offered| {
            gone.contains(offered.device.as_str())
        });
    actor.operations.expire(&actor.devices);
    if !gone.is_empty() {
        actor.announce_snapshot().await?;
    }
    Ok(())
}

pub(crate) async fn activate(
    actor: &mut Actor,
    request: w::ActivationRequest,
) -> Result<w::Activation> {
    actor.companion(&request.companion_id).await?;
    if !request.device_id.is_empty() && !actor.devices.contains_key(request.device_id.as_str()) {
        return Err(missing("the device is not connected"));
    }
    if let Some(active) = actor.activations.get(request.companion_id.as_str())
        && active.device_id == request.device_id
    {
        return Ok(active.clone());
    }
    let activated = assign(actor, &request.companion_id, &request.device_id).await?;
    actor.announce_snapshot().await?;
    Ok(activated)
}

/// Moves a companion to a device, or away from every one, under a new
/// generation.
async fn assign(actor: &mut Actor, companion: &str, device: &str) -> Result<w::Activation> {
    let companion_id = CompanionId::try_from(companion.to_owned())
        .map_err(|_| invalid("invalid companion identifier"))?;
    let mut tx = actor.db.begin().await?;
    let generation = sqlx::query_scalar::<_, i64>(
        "UPDATE device_generation SET generation=generation+1 WHERE id=1 RETURNING generation",
    )
    .fetch_one(&mut *tx)
    .await?;
    let activated = w::Activation {
        device_id: device.into(),
        companion_id: companion.into(),
        generation: u64::try_from(generation)?,
        ..Default::default()
    };
    store::put(&mut tx, companion, &activated).await?;
    tx.commit().await?;
    crate::voice::stop_speech(actor, companion);
    actor.operations.stop(
        &actor.devices,
        "The companion left the device.",
        |offered| offered.operation.companion_id == companion,
    );
    let previous = actor.activations.insert(companion_id, activated.clone());
    if let Some(previous) = previous {
        let receiver = calls::receiver(&previous.device_id);
        actor
            .approvals
            .refuse(|card| card.companion_id == companion && card.receiver == receiver);
        perception::push_watch(actor, &previous.device_id).await?;
    }
    if !device.is_empty() {
        perception::push_watch(actor, device).await?;
        crate::companion::reactions::react(actor, companion, None);
    }
    Ok(activated)
}

/// Whether the companion's active device perceives something to watch.
pub(crate) fn senses(actor: &Actor, companion: &str) -> bool {
    actor
        .activations
        .get(companion)
        .and_then(|active| actor.devices.get(active.device_id.as_str()))
        .is_some_and(Device::senses)
}

#[cfg(test)]
mod tests;
