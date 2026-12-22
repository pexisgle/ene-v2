//! Devices on their one connection: who is reachable, what each may do, and
//! the operations the host offers them.

pub(crate) mod grants;
mod helpers;
pub(crate) mod perception;

use crate::{
    actor::{Actor, Host, id},
    approval::Operation,
    error::{conflict, denied, invalid, missing},
    store,
};
use anyhow::{Context, Result};
use ene_core::id::{ClientId, CompanionId};
use ene_core::policy::{PermissionIntent, Risk, Subject};
use ene_rpc::{self as w, event::Payload, host_message::Payload as Send};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

/// How long a dropped device stays usable while it reconnects.
pub(crate) const GRACE: Duration = Duration::from_secs(30);
/// How long an offered operation may wait for its result.
const DEADLINE: Duration = Duration::from_secs(180);
/// How often each side proves it is still there; tests keep the same ratio.
pub(crate) const PING: Duration = Duration::from_millis(if cfg!(test) { 800 } else { 10_000 });
/// Silence past this counts as a dropped connection; tests wait less.
pub(crate) const SILENCE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 25 });

/// A device the host can reach, or one reconnecting within [`GRACE`].
pub(crate) struct Device {
    label: String,
    declared: Vec<w::Capability>,
    /// What the person decided about the switches of this device, by grant key:
    /// one entry per switch they moved, either way.
    decisions: BTreeMap<String, bool>,
    /// The grant keys that are granted here before the person decides: the list
    /// this host was started with, and what the managed desktop declares it may
    /// use. Computed again from every new declaration, so a capability declared
    /// later still starts out as it was meant to.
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

    /// Whether the person granted a capability here: what they decided about
    /// the switch it is held under, else the default.
    fn granted(&self, capability: &w::Capability) -> bool {
        self.granted_key(grants::key(capability))
    }

    fn granted_key(&self, grant: &str) -> bool {
        self.decisions
            .get(grant)
            .copied()
            .unwrap_or_else(|| self.defaults.iter().any(|name| name == grant))
    }

    /// Every grant key this device holds, decided or defaulted.
    fn grant_keys(&self) -> impl Iterator<Item = &str> {
        self.decisions
            .keys()
            .chain(self.defaults.iter())
            .map(String::as_str)
    }

    pub(crate) fn connected(&self) -> bool {
        self.link.is_some()
    }

    pub(crate) fn offers(&self, capability: &str) -> bool {
        self.capabilities
            .iter()
            .any(|entry| entry.name == capability)
    }

    /// The granted capabilities a call may name. A sense is not one of them: it
    /// is what the device reports by itself, so nothing calls it.
    pub(crate) fn callable(&self) -> impl Iterator<Item = &w::Capability> {
        self.capabilities
            .iter()
            .filter(|capability| !capability.sense)
    }

    /// Whether this device perceives something by itself, which a companion
    /// needs before it has anything to watch.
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

    pub(crate) fn send(&self, payload: Send) {
        if let Some(link) = &self.link {
            let _closed = link.sender.send(w::HostMessage {
                payload: Some(payload),
                ..Default::default()
            });
        }
    }
}

fn cancel_message(id: &str) -> Send {
    Send::Cancel(Box::new(w::Id {
        id: id.into(),
        ..Default::default()
    }))
}

/// Whether a call ends with the connection: the device says so, as gestures
/// and screen work do, since by the time it is back the screen or the
/// conversation has moved on.
fn immediate(device: Option<&Device>, capability: &str) -> bool {
    device.is_some_and(|device| {
        device
            .declared
            .iter()
            .any(|declared| declared.name == capability && declared.immediate)
    })
}

pub(crate) struct Dispatch {
    pub operation: w::DeviceOperation,
    device: String,
    deadline: Instant,
    started: bool,
    cancel: tokio_util::sync::CancellationToken,
    reply: oneshot::Sender<w::OperationResult>,
}

impl Dispatch {
    fn live(&self) -> bool {
        self.deadline > Instant::now() && !self.reply.is_closed() && !self.cancel.is_cancelled()
    }

    /// Answers the waiting run without a device result: a started operation
    /// may have changed something, an unstarted one did nothing.
    fn abandon(self, reason: &str) {
        let (outcome, status) = if self.started {
            (w::Outcome::Unknown, "OUTCOME_UNCERTAIN")
        } else {
            (w::Outcome::Failed, "FAILED")
        };
        let _closed = self.reply.send(w::OperationResult {
            id: self.operation.id,
            outcome: outcome.into(),
            result_json: json!({"status": status, "reason": reason}).to_string(),
            ..Default::default()
        });
    }
}

/// Drops the operations `stop` picks, telling their devices to stop too.
fn stop_where(actor: &mut Actor, reason: &str, stop: impl Fn(&Dispatch) -> bool) {
    let ids: Vec<_> = actor
        .device_ops
        .iter()
        .filter(|(_, dispatch)| stop(dispatch))
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        if let Some(dispatch) = actor.device_ops.remove(&id) {
            if let Some(device) = actor.devices.get(dispatch.device.as_str()) {
                device.send(cancel_message(&id));
            }
            dispatch.abandon(reason);
        }
    }
}

fn next_number() -> u64 {
    static NUMBER: AtomicU64 = AtomicU64::new(1);
    NUMBER.fetch_add(1, Ordering::Relaxed)
}

/// One device connection, named by its first `hello`. Dropping it tells the
/// actor the connection is gone; a newer connection of the same device is
/// never affected.
pub(crate) struct Connection {
    host: Host,
    sender: mpsc::UnboundedSender<w::HostMessage>,
    number: u64,
    device: Option<String>,
}

impl Connection {
    pub(crate) fn new(host: Host, sender: mpsc::UnboundedSender<w::HostMessage>) -> Self {
        Self {
            host,
            sender,
            number: next_number(),
            device: None,
        }
    }

    pub(crate) async fn receive(&mut self, message: w::DeviceMessage) -> Result<()> {
        let (number, sender, named) = (self.number, self.sender.clone(), self.device.clone());
        let device = self
            .host
            .call(move |actor| {
                Box::pin(async move { receive(actor, number, sender, named, message).await })
            })
            .await?;
        self.device = Some(device);
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(device) = self.device.take() {
            let (host, number) = (self.host.clone(), self.number);
            tokio::spawn(async move {
                let _stopped = host
                    .call(move |actor| {
                        Box::pin(async move {
                            disconnect(actor, &device, number);
                            Ok(())
                        })
                    })
                    .await;
            });
        }
    }
}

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
        P::Claim(claim) => self::claim(actor, &device, &claim.id)?,
        P::Result(result) => self::result(actor, &device, *result)?,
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
    // What a person allowed for a run held for this connection's declaration.
    actor
        .approvals
        .for_run
        .retain(|grant| grant.device != id.as_str());
    // What this device declared before and what the person decided, so an
    // edited plugin can be told from a reconnecting one: in memory while it is
    // known, as the last start saved it otherwise. The defaults are worked out
    // again from this declaration, so a capability it declares from now on
    // starts out as it was meant to.
    let (previous, decisions) = match actor.devices.remove(&id) {
        Some(device) => (grants::fingerprint(&device.declared), device.decisions),
        None => (
            grants::declared(actor, &id).await?,
            grants::decisions(actor, &id).await?,
        ),
    };
    let defaults = grants::defaults(actor, &id, &hello.capabilities);
    let mut device = Device {
        label: hello.label,
        declared: hello.capabilities,
        decisions,
        defaults,
        capabilities: Vec::new(),
        link: Some(Link { number, sender }),
        offline: Instant::now(),
    };
    device.refresh();
    actor.devices.insert(id.clone(), device);
    grants::remember(actor, &id).await?;
    redeclared(actor, id.as_str(), &previous).await?;
    retire(actor, id.as_str());
    if fresh {
        reconcile(actor, id.as_str(), &hello.unfinished);
        perception::push_watch(actor, id.as_str()).await?;
    }
    let mut db = actor.db.acquire().await?;
    let companions: Vec<w::Companion> = store::list(&mut db, "companion").await?;
    drop(db);
    // A companion with no device, or whose device is gone, comes along.
    for companion in companions {
        let homeless = actor
            .activations
            .get(companion.id.as_str())
            .is_none_or(|active| !actor.devices.contains_key(active.device_id.as_str()));
        if homeless {
            assign(actor, &companion.id, id.as_str()).await?;
        }
    }
    actor.announce_snapshot().await?;
    Ok(id.as_str().to_owned())
}

/// Withdraws what an earlier declaration covered but this one does not.
///
/// A plugin carries its revision in its capability schemas, so an edited or
/// replaced plugin declares different ones: it is another receiver, and the
/// approval a person gave the old one does not carry over. Its standing
/// allows, its group grant and any waiting card go, an approval taken
/// before the re-declaration fails its last check, and a call it had already
/// offered but not started is stopped rather than started on the new one.
async fn redeclared(actor: &mut Actor, device: &str, previous: &[(String, String)]) -> Result<()> {
    let declared = actor
        .devices
        .get(device)
        .map_or_default(|entry| grants::fingerprint(&entry.declared));
    let mut operations = Vec::new();
    for (name, recognized) in previous {
        let unchanged = declared.iter().any(|(current, current_recognized)| {
            current == name && current_recognized == recognized
        });
        if !unchanged {
            operations.push(name.clone());
        }
    }
    if operations.is_empty() {
        return Ok(());
    }
    // A call already offered for one of the changed capabilities is never
    // started on the new declaration: it was approved against the old one,
    // whose allow is going now.
    stop_where(actor, "The capability changed.", |dispatch| {
        dispatch.device == device
            && !dispatch.started
            && operations.contains(&dispatch.operation.capability)
    });
    grants::forget(actor, device, &operations).await?;
    crate::approval::revoke_capabilities(actor, device, &operations).await
}

/// Stops what a device can no longer do: operations and approvals of a
/// capability it stopped declaring or the person stopped granting.
fn retire(actor: &mut Actor, device: &str) {
    let Some(entry) = actor.devices.get(device) else {
        return;
    };
    let usable: Vec<String> = entry
        .capabilities
        .iter()
        .map(|capability| capability.name.clone())
        .collect();
    stop_where(
        actor,
        "The capability is no longer available.",
        |dispatch| dispatch.device == device && !usable.contains(&dispatch.operation.capability),
    );
    actor.approvals.pending.retain(|_, pending| {
        pending.card.device_id != device || usable.contains(&pending.card.operation)
    });
}

/// Picks up where a reconnecting device left off, so nothing runs twice.
fn reconcile(actor: &mut Actor, device: &str, unfinished: &[String]) {
    let mut claims = Vec::new();
    let mut lost = Vec::new();
    for (id, dispatch) in &actor.device_ops {
        if dispatch.device != device {
            continue;
        }
        match (dispatch.started, unfinished.contains(id)) {
            (false, false) => {
                if let Some(entry) = actor.devices.get(device) {
                    entry.send(Send::Operation(Box::new(dispatch.operation.clone())));
                }
            }
            (false, true) => claims.push(id.clone()),
            (true, true) => {}
            (true, false) => lost.push(id.clone()),
        }
    }
    for id in lost {
        if let Some(dispatch) = actor.device_ops.remove(&id) {
            dispatch.abandon("The device lost the operation while it was running.");
        }
    }
    for id in claims {
        let _refused = claim(actor, device, &id);
    }
    if let Some(entry) = actor.devices.get(device) {
        for id in unfinished {
            if !actor.device_ops.contains_key(id) {
                entry.send(cancel_message(id));
            }
        }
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
    let entry = actor.devices.get(device);
    let ending: std::collections::HashSet<String> = actor
        .device_ops
        .values()
        .filter(|dispatch| {
            dispatch.device == device && immediate(entry, &dispatch.operation.capability)
        })
        .map(|dispatch| dispatch.operation.capability.clone())
        .collect();
    actor.observations.remove(device);
    stop_where(actor, "The device disconnected.", |dispatch| {
        dispatch.device == device && ending.contains(&dispatch.operation.capability)
    });
}

/// Retires devices whose grace ran out and operations that can no longer
/// finish.
pub(crate) async fn expire(actor: &mut Actor) -> Result<()> {
    let gone: Vec<String> = actor
        .devices
        .iter()
        .filter(|(_, device)| !device.connected() && device.offline.elapsed() >= GRACE)
        .map(|(id, _)| id.as_str().to_owned())
        .collect();
    actor
        .devices
        .retain(|id, _| !gone.iter().any(|gone| gone == id.as_str()));
    actor
        .approvals
        .pending
        .retain(|_, pending| !gone.contains(&pending.card.device_id));
    stop_where(actor, "The device did not reconnect.", |dispatch| {
        gone.contains(&dispatch.device)
    });
    stop_where(actor, "The operation expired.", |dispatch| !dispatch.live());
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
    if !actor.devices.contains_key(request.device_id.as_str()) {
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

/// Moves a companion to a device under a new generation.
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
    sqlx::query(
        "INSERT INTO records(kind,id,revision,body) VALUES('activation',?,1,?)
                 ON CONFLICT(kind,id) DO UPDATE SET revision=revision+1,body=excluded.body",
    )
    .bind(companion)
    .bind(sqlx::types::Json(&activated))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    crate::voice::stop_speech(actor, companion);
    crate::character::reactions::cancel_character_event(actor, companion);
    stop_where(
        actor,
        "The companion moved to another device.",
        |dispatch| dispatch.operation.companion_id == companion,
    );
    actor.approvals.pending.retain(|_, pending| {
        pending.card.companion_id != companion || pending.card.device_id.is_empty()
    });
    let previous = actor.activations.insert(companion_id, activated.clone());
    if let Some(previous) = previous {
        perception::push_watch(actor, &previous.device_id).await?;
    }
    perception::push_watch(actor, device).await?;
    actor.emit(Payload::Activation(Box::new(activated.clone())));
    Ok(activated)
}

pub(crate) fn active<'a>(
    actor: &'a Actor,
    device: &str,
    generation: u64,
) -> Result<&'a w::Activation> {
    if !actor.devices.contains_key(device) {
        return Err(denied("the device is not connected"));
    }
    actor
        .activations
        .values()
        .find(|active| active.device_id == device && active.generation == generation)
        .ok_or_else(|| denied("device is not active"))
}

pub(crate) fn require_device(actor: &Actor, device: &str, generation: u64) -> Result<()> {
    if generation == 0 && actor.devices.contains_key(device) {
        return Ok(());
    }
    active(actor, device, generation).map(|_| ())
}

/// Whether the companion's active device reports something by itself, which is
/// what a companion needs before it has anything to watch.
pub(crate) fn senses(actor: &Actor, companion: &str) -> bool {
    actor
        .activations
        .get(companion)
        .and_then(|active| actor.devices.get(active.device_id.as_str()))
        .is_some_and(Device::senses)
}

pub(crate) fn prepare_device(
    actor: &Actor,
    companion: &str,
    capability: &str,
    args: Map<String, Value>,
) -> Result<PermissionIntent> {
    let active = actor
        .activations
        .get(companion)
        .ok_or_else(|| missing("no active device"))?;
    let device = actor
        .devices
        .get(active.device_id.as_str())
        .ok_or_else(|| missing("the device is not connected"))?;
    let declared = device
        .capabilities
        .iter()
        .find(|entry| entry.name == capability)
        .ok_or_else(|| denied("capability has not been granted"))?;
    // A sense is what a device reports by itself, so nothing calls it.
    if declared.sense {
        return Err(invalid("capability is not a tool"));
    }
    let schema: Value = serde_json::from_str(&declared.schema_json)?;
    if !jsonschema::is_valid(&schema, &Value::Object(args.clone())) {
        return Err(invalid("capability arguments do not match schema"));
    }
    // What the call acts on is the capability's own declaration, read from the
    // arguments it names: never the capability's name nor an argument's.
    let risk = if helpers::read_only(declared) {
        Risk::ReadOnly
    } else {
        Risk::Write
    };
    // Presentation only: what the capability calls itself, or what it says it
    // does, and the device as a person named it, never its identifier.
    let title = if declared.title.is_empty() {
        declared.description.clone()
    } else {
        declared.title.clone()
    };
    let mut intent = PermissionIntent::new(receiver(&active.device_id), capability, args)?
        .risk(risk)
        .title(title)
        .receiver_label(device.label.clone())
        .on_device(active.device_id.clone(), active.generation);
    for subject in declared_subjects(declared, intent.arguments())? {
        intent = intent.subject(subject);
    }
    Ok(intent)
}

/// The receiver a device's calls are approved under: the device they happen on,
/// whether the call is one of its capabilities or the host's own watch.
pub(crate) fn receiver(device: &str) -> String {
    format!("device/{device}")
}

/// The call that sets one window watch of the companion's active device, which
/// is bound and approved exactly as a call of that device's own capabilities: a
/// watch sends what the device sees to the model, so it is no freer than they
/// are. The title is presentation only.
pub(crate) fn prepare_watch(
    actor: &Actor,
    companion: &str,
    args: Map<String, Value>,
) -> Result<PermissionIntent> {
    let active = actor
        .activations
        .get(companion)
        .ok_or_else(|| missing("no active device"))?;
    let device = actor
        .devices
        .get(active.device_id.as_str())
        .ok_or_else(|| missing("the device is not connected"))?;
    Ok(
        PermissionIntent::new(receiver(&active.device_id), "watch", args)?
            .risk(Risk::ReadOnly)
            .title("ウィンドウの変化を見張る")
            .receiver_label(device.label.clone())
            .on_device(active.device_id.clone(), active.generation),
    )
}

/// The subjects one call carries, from what its capability declares. A declared
/// command is refused when the call does not name it, since a command is
/// approved per command and a call approved as a tool call would run anything.
fn declared_subjects(
    capability: &w::Capability,
    arguments: &Map<String, Value>,
) -> Result<Vec<Subject>> {
    let mut subjects = Vec::with_capacity(capability.subjects.len());
    for declared in &capability.subjects {
        let text = match arguments.get(declared.argument.as_str()) {
            Some(Value::String(text)) => Some(text),
            // A path or a URL the call does not name is nothing to approve.
            None => None,
            Some(_) => return Err(invalid("capability subject is not text")),
        };
        let subject = match (declared.kind.as_known(), text) {
            (Some(w::SubjectKind::Command), Some(text)) => Subject::Command(vec![text.clone()]),
            (Some(w::SubjectKind::Command), None) => {
                return Err(invalid("capability command is missing"));
            }
            (Some(w::SubjectKind::Path), Some(text)) => Subject::Path(text.clone()),
            (Some(w::SubjectKind::Url), Some(text)) => Subject::Url(text.clone()),
            (Some(w::SubjectKind::Path | w::SubjectKind::Url), None) => continue,
            // A kind the host does not know was refused when the device said
            // hello; a declaration that reaches here is not one to approve.
            _ => return Err(invalid("capability subject is not declared")),
        };
        subjects.push(subject);
    }
    Ok(subjects)
}

/// The operation one committed call offered its device, and the answer to wait
/// for.
pub(crate) type Offered = (String, oneshot::Receiver<w::OperationResult>);

/// Offers an approved call to its device, as the commit of a guarded call.
/// Nothing reaches a device before the approval, and only the exact call
/// approved: the caller verified the approval in this same turn, and the device
/// must still declare the capability it was approved for.
pub(crate) async fn dispatch(
    actor: &mut Actor,
    operation: &Operation,
    action: &PermissionIntent,
) -> Result<Offered> {
    if operation.cancel.is_cancelled() {
        return Err(denied("operation cancelled"));
    }
    // The device must still offer the capability the call was approved for.
    if prepare_device(
        actor,
        &operation.companion,
        action.operation(),
        action.arguments().clone(),
    )? != *action
    {
        return Err(conflict("device capability changed after approval"));
    }
    let Some((device, _)) = action.device() else {
        return Err(invalid("device binding required"));
    };
    let capability = action.operation();
    let entry = actor.devices.get(device.as_str());
    let connected = entry.is_some_and(Device::connected);
    if immediate(entry, capability) && !connected {
        return Err(conflict("the active device is not connected"));
    }
    let id = id();
    let (reply, receive) = oneshot::channel();
    let offered = w::DeviceOperation {
        id: id.clone(),
        capability: capability.to_owned(),
        arguments_json: serde_json::to_string(action.arguments())?,
        companion_id: operation.companion.clone(),
        run_id: operation.run.clone(),
        ..Default::default()
    };
    if let Some(entry) = actor.devices.get(device.as_str()) {
        entry.send(Send::Operation(Box::new(offered.clone())));
    }
    actor.device_ops.insert(
        id.clone(),
        Dispatch {
            operation: offered,
            device: device.clone(),
            deadline: Instant::now() + DEADLINE,
            started: false,
            cancel: operation.cancel.clone(),
            reply,
        },
    );
    Ok((id, receive))
}

/// Lets a device begin an offered operation once, after checking it is still
/// wanted and still allowed.
pub(crate) fn claim(actor: &mut Actor, device: &str, id: &str) -> Result<()> {
    let Some(dispatch) = actor.device_ops.get_mut(id) else {
        if let Some(entry) = actor.devices.get(device) {
            entry.send(cancel_message(id));
        }
        return Err(missing("operation expired"));
    };
    if dispatch.device != device {
        return Err(denied("operation belongs to a different device"));
    }
    if dispatch.started {
        return Err(conflict("operation was already started"));
    }
    let allowed = actor
        .devices
        .get(device)
        .is_some_and(|entry| entry.offers(&dispatch.operation.capability));
    if !dispatch.live() || !allowed {
        stop_where(actor, "The operation was no longer allowed.", |dispatch| {
            dispatch.operation.id == id
        });
        return Err(conflict("operation is no longer allowed"));
    }
    // Recorded before the device hears it, so a reconnect never starts it twice.
    dispatch.started = true;
    if let Some(entry) = actor.devices.get(device) {
        entry.send(Send::Start(Box::new(w::Id {
            id: id.into(),
            ..Default::default()
        })));
    }
    Ok(())
}

pub(crate) fn result(actor: &mut Actor, device: &str, result: w::OperationResult) -> Result<()> {
    let dispatch = actor
        .device_ops
        .get(&result.id)
        .ok_or_else(|| missing("operation expired"))?;
    if !dispatch.started || dispatch.device != device {
        return Err(denied("operation belongs to a different device"));
    }
    if !matches!(
        result.outcome.as_known(),
        Some(w::Outcome::Completed | w::Outcome::Failed | w::Outcome::Unknown)
    ) || result.result_json.len() > 65536
    {
        return Err(invalid("invalid device operation outcome"));
    }
    if let Some(frame) = result.frame.as_option() {
        helpers::frame(&result, frame)?;
    }
    if let Some(dispatch) = actor.device_ops.remove(&result.id) {
        let _closed = dispatch.reply.send(result);
    }
    Ok(())
}

impl Host {
    pub(crate) async fn run_device(
        &self,
        operation: &Operation,
        action: PermissionIntent,
    ) -> Result<w::OperationResult> {
        // The offer itself is what the actor must do before the call runs.
        let scope = Operation {
            brief: String::new(),
            ..operation.clone()
        };
        let candidate = action.clone();
        let cancel = operation.cancel.clone();
        crate::approval::guarded(
            self,
            operation,
            action,
            move |actor| {
                Box::pin(async move { dispatch(actor, &scope, &candidate).await })
            },
            move |(id, result)| async move {
                tokio::select! {
                    () = cancel.cancelled() => {
                        let _stopped = self.call(move |actor| Box::pin(async move {
                            stop_where(actor, "The run was stopped.", |dispatch| dispatch.operation.id == id);
                            Ok(())
                        })).await;
                        Err(denied("operation cancelled"))
                    }
                    result = result => Ok(result.unwrap_or_else(|_| w::OperationResult {
                        outcome: w::Outcome::Unknown.into(),
                        result_json: json!({
                            "status":"OUTCOME_UNCERTAIN",
                            "reason":"The device did not return a result. Verify the actual outcome before taking further action."
                        }).to_string(),
                        ..Default::default()
                    })),
                }
            },
        )
        .await
    }
}

/// Connects a test device and grants every capability it declares.
#[cfg(test)]
pub(crate) async fn connect(
    actor: &mut Actor,
    id: &str,
    capabilities: Vec<w::Capability>,
) -> Result<(u64, mpsc::UnboundedReceiver<w::HostMessage>)> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let mut names: Vec<String> = capabilities
        .iter()
        .map(|c| grants::key(c).to_owned())
        .collect();
    names.dedup();
    let number = next_number();
    let hello = w::DeviceHello {
        id: id.into(),
        capabilities,
        ..Default::default()
    };
    self::hello(actor, number, sender, hello).await?;
    for name in names {
        let grant = w::CapabilityGrant {
            device_id: id.into(),
            name,
            granted: true,
            ..Default::default()
        };
        grants::set(actor, grant).await?;
    }
    Ok((number, receiver))
}

#[cfg(test)]
mod tests;
