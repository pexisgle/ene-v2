//! The calls a companion makes on its active device: each is bound to that
//! activation, carries what the device declared about it, and is offered only
//! once it is approved.

use super::{Device, perception};
use crate::{
    actor::{Actor, Host, id},
    agent::ToolOutput,
    approval::Operation,
    error::{conflict, denied, invalid, missing},
};
use anyhow::{Context as _, Result};
use ene_core::policy::{PermissionIntent, Scope, Subject};
use ene_rpc as w;
use serde_json::{Map, Value};
use tokio::sync::oneshot;

/// The receiver a device's calls are approved under.
pub(crate) fn receiver(device: &str) -> String {
    format!("device/{device}")
}

/// A call on the companion's active device, bound to that activation of it.
fn on_active_device<'a>(
    actor: &'a Actor,
    companion: &str,
    operation: &str,
    args: Map<String, Value>,
) -> Result<(PermissionIntent, &'a Device)> {
    let active = actor
        .activations
        .get(companion)
        .ok_or_else(|| missing("no active device"))?;
    let device = actor
        .devices
        .get(active.device_id.as_str())
        .ok_or_else(|| missing("the device is not connected"))?;
    let intent = PermissionIntent::new(receiver(&active.device_id), operation, args)?
        .known_as(device.label.clone())
        .on_device(active.device_id.clone(), active.generation);
    Ok((intent, device))
}

/// The call of a granted capability, with what its device declared about it:
/// nothing is read off the capability's name nor an argument's. A dialogue turn
/// calls only what its device offers the dialogue.
pub(crate) fn prepare(
    actor: &Actor,
    operation: &Operation,
    capability: &str,
    args: Map<String, Value>,
) -> Result<PermissionIntent> {
    let (intent, device) = on_active_device(actor, &operation.companion, capability, args)?;
    let declared = device
        .capability(capability)
        .ok_or_else(|| denied("capability has not been granted"))?;
    // A sense is what a device reports by itself, so nothing calls it.
    if declared.sense {
        return Err(invalid("capability is not a tool"));
    }
    if matches!(operation.scope, Scope::Turn(_)) && !declared.dialogue {
        return Err(denied("capability is not offered to the dialogue"));
    }
    let schema: Value = serde_json::from_str(&declared.schema_json)?;
    if !jsonschema::is_valid(&schema, &Value::Object(intent.arguments().clone())) {
        return Err(invalid("capability arguments do not match schema"));
    }
    let title = if declared.title.is_empty() {
        &declared.description
    } else {
        &declared.title
    };
    let subjects = subjects(declared, intent.arguments())?;
    let intent = intent.read_only(declared.read_only).titled(title.clone());
    Ok(subjects.into_iter().fold(intent, PermissionIntent::subject))
}

/// The subjects one call carries. A call that leaves out its declared command is
/// refused: approved as a plain call, it could run anything.
fn subjects(capability: &w::Capability, arguments: &Map<String, Value>) -> Result<Vec<Subject>> {
    let mut subjects = Vec::with_capacity(capability.subjects.len());
    for declared in &capability.subjects {
        let text = match arguments.get(declared.argument.as_str()) {
            Some(Value::String(text)) => Some(text.clone()),
            None => None,
            Some(_) => return Err(invalid("capability subject is not text")),
        };
        let subject = match (declared.kind.as_known(), text) {
            (Some(w::SubjectKind::Command), Some(text)) => Subject::Command(vec![text]),
            (Some(w::SubjectKind::Command), None) => {
                return Err(invalid("capability command is missing"));
            }
            (Some(w::SubjectKind::Path), Some(text)) => Subject::Path(text),
            (Some(w::SubjectKind::Url), Some(text)) => Subject::Url(text),
            (Some(w::SubjectKind::Path | w::SubjectKind::Url), None) => continue,
            _ => return Err(invalid("capability subject is not declared")),
        };
        subjects.push(subject);
    }
    Ok(subjects)
}

/// The id of an operation a device was offered, and the answer to wait for.
type Pending = (String, oneshot::Receiver<w::OperationResult>);

/// Offers a call to its device, as the commit of a guarded call: the approval was
/// verified in this same turn, and the device must still declare what it covers.
pub(super) fn offer(
    actor: &mut Actor,
    operation: &Operation,
    action: &PermissionIntent,
) -> Result<Pending> {
    if operation.cancel.is_cancelled() {
        return Err(denied("operation cancelled"));
    }
    let (capability, arguments) = (action.operation(), action.arguments().clone());
    if prepare(actor, operation, capability, arguments)? != *action {
        return Err(conflict("device capability changed after approval"));
    }
    let (name, _) = action
        .device()
        .ok_or_else(|| invalid("device binding required"))?;
    let device = actor.devices.get(name.as_str());
    let immediate = device
        .and_then(|device| device.capability(capability))
        .is_some_and(|declared| declared.immediate);
    if immediate && !device.is_some_and(Device::connected) {
        return Err(conflict("the active device is not connected"));
    }
    let id = id();
    let offered = w::DeviceOperation {
        id: id.clone(),
        capability: capability.to_owned(),
        arguments_json: serde_json::to_string(action.arguments())?,
        companion_id: operation.companion.clone(),
        ..Default::default()
    };
    let answer = actor.operations.offer(
        &actor.devices,
        name,
        immediate,
        offered,
        operation.cancel.clone(),
    );
    Ok((id, answer))
}

impl Host {
    /// Runs one capability of the companion's active device.
    pub(crate) async fn run_device(
        &self,
        operation: &Operation,
        capability: String,
        arguments: Map<String, Value>,
    ) -> Result<ToolOutput> {
        let scope = operation.clone();
        let action = self
            .call(async move |actor| prepare(actor, &scope, &capability, arguments))
            .await?;
        let (scope, cancel) = (operation.clone(), operation.cancel.clone());
        crate::approval::guarded(
            self,
            operation,
            action,
            async move |actor, intent| offer(actor, &scope, intent),
            move |(id, answer)| async move {
                let result = tokio::select! {
                    () = cancel.cancelled() => {
                        let _stopped = self.call(async move |actor| {
                            let run = |offered: &super::operations::Offered| offered.operation.id == id;
                            actor.operations.stop(&actor.devices, "The run was stopped.", run);
                            Ok(())
                        }).await;
                        return Err(denied("operation cancelled"));
                    }
                    result = answer => result.context("the host stopped")?,
                };
                // Only a device that completed the call did what it said.
                Ok(ToolOutput {
                    text: result.result_json,
                    frame: result.frame.into_option(),
                    failed: result.outcome != w::Outcome::Completed,
                })
            },
        )
        .await
    }

    /// Keeps one window watch of the companion, or lets it go. A watch sends the
    /// titles of windows to the model, so it is approved like every other call on
    /// the device it is bound to.
    pub(crate) async fn set_watch(
        &self,
        operation: &Operation,
        call: perception::WatchCall,
    ) -> Result<ToolOutput> {
        let arguments = serde_json::from_value(serde_json::to_value(&call)?)?;
        let companion = operation.companion.clone();
        let intent = self
            .call(async move |actor| {
                let (intent, _) = on_active_device(actor, &companion, "watch", arguments)?;
                Ok(intent.read_only(true).titled("ウィンドウの変化を見張る"))
            })
            .await?;
        let companion = operation.companion.clone();
        crate::approval::guarded(
            self,
            operation,
            intent,
            async move |actor, _| {
                // The device may have lost its sense since the run began.
                if !super::senses(actor, &companion) {
                    return Err(denied("the device has no sense to watch with"));
                }
                perception::watch(actor, &companion, call).await
            },
            |()| async { Ok("Watch recorded.".to_owned().into()) },
        )
        .await
    }
}
