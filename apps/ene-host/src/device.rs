pub(crate) mod grants;
mod helpers;
pub(crate) mod perception;

use crate::{
    actor::{Actor, Host, id},
    approval::{Authorization, Operation},
    error::{conflict, denied, invalid, missing},
    store,
};
use anyhow::{Context, Result};
use ene_core::id::{ClientId, CompanionId};
use ene_core::policy::{Action, Target};
use ene_rpc::{self as w, event::Payload};
use serde_json::{Map, Value};
use std::time::Duration;
use tokio::{
    sync::{broadcast, oneshot},
    time::Instant,
};

pub(crate) struct CaptureReceipt {
    run: String,
    id: String,
    expires: Instant,
}

pub(crate) struct Dispatch {
    pub operation: w::DeviceOperation,
    deadline: Instant,
    claimed: bool,
    authorization_revision: u64,
    cancel: tokio_util::sync::CancellationToken,
    reply: oneshot::Sender<w::DeviceResult>,
}

pub(crate) fn subscribe_operations(
    actor: &mut Actor,
    device: String,
    generation: u64,
) -> Result<(
    Vec<w::DeviceOperation>,
    broadcast::Receiver<w::DeviceOperation>,
)> {
    require_device(actor, &device, generation)?;
    // An interactive operation is claimed and answered on the subscription that
    // received it, so after a reconnect the unclaimed one is unreachable. It
    // would keep blocking every later screen operation until its deadline, so it
    // is dropped here together with the reply the waiting run holds.
    actor.device_ops.retain(|_, dispatch| {
        dispatch.claimed
            || dispatch.operation.capability != "desktop.input"
            || dispatch.operation.device_id != device
    });
    let pending = actor
        .device_ops
        .values()
        .filter(|dispatch| {
            let operation = &dispatch.operation;
            operation.device_id == device
                && (generation == 0 || operation.generation == generation)
                && operation.capability != "desktop.input"
                && dispatch.authorization_revision == actor.approvals.revision
                && !dispatch.claimed
                && !dispatch.cancel.is_cancelled()
                && dispatch.deadline > Instant::now()
                && !dispatch.reply.is_closed()
        })
        .map(|dispatch| dispatch.operation.clone())
        .collect();
    let receiver = actor
        .operations
        .entry((device, generation))
        .or_insert_with(|| broadcast::channel(64).0)
        .subscribe();
    Ok((pending, receiver))
}

pub(crate) async fn register_device(
    actor: &mut Actor,
    request: w::DeviceChange,
) -> Result<w::Device> {
    let key = store::key(request.mutation.as_option())?;
    let hash = store::fingerprint(&("register_device", &request))?;
    let mut device = request
        .device
        .into_option()
        .ok_or_else(|| invalid("device is missing"))?;
    let mut db = actor.db.acquire().await?;
    let receipt: Option<w::Device> = store::replay(&mut db, &key.request_key, &hash).await?;
    if let Some(saved) = &receipt {
        device.id.clone_from(&saved.id);
        if let Some(current) = actor.devices.get(saved.id.as_str()) {
            return Ok(current.clone());
        }
    } else if device.id.is_empty() {
        device.id = id();
    }
    let client =
        ClientId::try_from(device.id.clone()).map_err(|_| invalid("invalid device identifier"))?;
    if device.capabilities.len() > 32 || device.label.len() > 256 {
        return Err(invalid("invalid capability declaration"));
    }
    grants::validate(&device.capabilities)?;
    device.declared_capabilities = std::mem::take(&mut device.capabilities);
    let saved = store::get(&mut db, "device_grant", &device.id).await?;
    grants::apply(
        &mut device,
        saved.as_ref(),
        &actor.device_grants,
        actor.managed_device.as_ref() == Some(&client),
    );
    if receipt.is_none() {
        store::acknowledge(&mut db, &key.request_key, &hash, &device).await?;
    }
    drop(db);
    grants::update(actor, client, device).await
}

pub(crate) async fn activate(
    actor: &mut Actor,
    request: w::ActivationRequest,
) -> Result<w::Activation> {
    let key = store::key(request.mutation.as_option())?;
    actor.companion(&request.companion_id).await?;
    let companion_id = CompanionId::try_from(request.companion_id.clone())
        .map_err(|_| invalid("invalid companion identifier"))?;
    if !actor.devices.contains_key(request.device_id.as_str()) {
        return Err(missing("device not registered"));
    }
    let hash = store::fingerprint(&("activate", &actor.cursor.epoch, &request))?;
    let mut tx = actor.db.begin().await?;
    if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
        return Ok(saved);
    }
    let previous = actor.activations.get(&companion_id);
    let changed = previous
        .is_none_or(|active| !request.only_if_unassigned && active.device_id != request.device_id);
    let activated = if changed {
        let generation = sqlx::query_scalar::<_, i64>(
            "UPDATE device_generation SET generation=generation+1 WHERE id=1 RETURNING generation",
        )
        .fetch_one(&mut *tx)
        .await?;
        w::Activation {
            device_id: request.device_id,
            companion_id: request.companion_id,
            generation: u64::try_from(generation)?,
            ..Default::default()
        }
    } else {
        previous.context("activation missing")?.clone()
    };
    if changed {
        sqlx::query(
            "INSERT INTO records(kind,id,revision,body) VALUES('activation',?,1,?)
                     ON CONFLICT(kind,id) DO UPDATE SET revision=revision+1,body=excluded.body",
        )
        .bind(&activated.companion_id)
        .bind(sqlx::types::Json(&activated))
        .execute(&mut *tx)
        .await?;
    }
    store::acknowledge(&mut tx, &key.request_key, &hash, &activated).await?;
    tx.commit().await?;
    if changed {
        let companion = &activated.companion_id;
        crate::voice::stop_speech(actor, companion);
        crate::character::reactions::cancel_character_event(actor, companion);
        actor
            .device_ops
            .retain(|_, pending| pending.operation.companion_id != *companion);
        actor.approvals.pending.retain(|_, pending| {
            pending.card.companion_id != *companion || pending.card.device_id.is_empty()
        });
        actor.observations.remove(companion);
        actor.activations.insert(companion_id, activated.clone());
        actor.emit(Payload::Activation(Box::new(activated.clone())));
        actor.announce_snapshot().await?;
    }
    Ok(activated)
}

pub(crate) fn active<'a>(
    actor: &'a Actor,
    device: &str,
    generation: u64,
) -> Result<&'a w::Activation> {
    if !actor.devices.contains_key(device) {
        return Err(denied("device is not registered"));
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

pub(crate) fn prepare_device(
    actor: &Actor,
    companion: &str,
    capability: &str,
    args: Map<String, Value>,
) -> Result<Action> {
    let active = actor
        .activations
        .get(companion)
        .ok_or_else(|| missing("no active device"))?;
    let device = actor
        .devices
        .get(active.device_id.as_str())
        .ok_or_else(|| missing("no active device"))?;
    let declared = device
        .capabilities
        .iter()
        .find(|entry| entry.name == capability)
        .ok_or_else(|| denied("capability has not been granted"))?;
    let schema: Value = serde_json::from_str(&declared.schema_json)?;
    if !jsonschema::is_valid(&schema, &Value::Object(args.clone())) {
        return Err(invalid("capability arguments do not match schema"));
    }
    Action::new(
        Target {
            receiver: format!("device/{}", device.id),
            revision: store::fingerprint(declared)?,
            operation: capability.into(),
            effect: helpers::effect(capability, &args),
            device: Some((device.id.clone(), active.generation)),
        },
        args,
    )
    .map(|action| {
        action.with_confirmation(declared.approval == w::capability::Approval::AlwaysConfirm)
    })
}

pub(crate) fn dispatch(
    actor: &mut Actor,
    operation: &Operation,
    action: &Action,
    authorization: &Authorization,
) -> Result<oneshot::Receiver<w::DeviceResult>> {
    authorization.verify(actor, operation, action)?;
    let candidate = prepare_device(
        actor,
        &operation.companion,
        &action.target().operation,
        action.arguments().clone(),
    )?;
    candidate.verify(&authorization.digest)?;
    let Some((device, generation)) = &action.target().device else {
        return Err(invalid("device binding required"));
    };
    let interactive = action.target().operation == "desktop.input";
    if interactive {
        if operation.run.is_empty()
            || actor.device_ops.values().any(|pending| {
                pending.operation.device_id == *device
                    && pending.operation.capability == "desktop.input"
            })
        {
            return Err(conflict(
                "another screen operation is in progress or a work run is missing",
            ));
        }
        if action.arguments().get("action").and_then(Value::as_str) != Some("screenshot")
            && !actor.device_frames.get(generation).is_some_and(|frame| {
                frame.run == operation.run
                    && frame.expires > Instant::now()
                    && action.arguments().get("frame_id").and_then(Value::as_str) == Some(&frame.id)
            })
        {
            return Err(conflict("capture a fresh screenshot for this work run"));
        }
    }
    let cancel = operation.cancel.clone();
    let operation = w::DeviceOperation {
        id: id(),
        device_id: device.clone(),
        capability: action.target().operation.clone(),
        arguments_json: serde_json::to_string(action.arguments())?,
        generation: *generation,
        companion_id: operation.companion.clone(),
        run_id: operation.run.clone(),
        ..Default::default()
    };
    let (reply, receive) = oneshot::channel();
    // Generation zero subscribes to all current activations of this device.
    let mut delivered = false;
    for key in [(device.clone(), *generation), (device.clone(), 0)] {
        if let Some(sender) = actor.operations.get(&key) {
            delivered |= sender.send(operation.clone()).is_ok();
        }
    }
    if interactive {
        if !delivered {
            return Err(conflict("the active device is not connected"));
        }
        actor.device_frames.remove(generation);
    }
    actor.device_ops.insert(
        operation.id.clone(),
        Dispatch {
            operation,
            deadline: Instant::now() + Duration::from_secs(180),
            claimed: false,
            authorization_revision: authorization.revision,
            cancel,
            reply,
        },
    );
    Ok(receive)
}

pub(crate) fn claim_device(
    actor: &mut Actor,
    request: &w::DeviceClaim,
) -> Result<w::DeviceOperation> {
    active(actor, &request.device_id, request.generation)?;
    let dispatch = actor
        .device_ops
        .get_mut(&request.operation_id)
        .ok_or_else(|| missing("operation expired"))?;
    if dispatch.operation.device_id != request.device_id
        || dispatch.operation.generation != request.generation
    {
        return Err(denied("operation belongs to a different activation"));
    }
    if dispatch.claimed
        || dispatch.authorization_revision != actor.approvals.revision
        || dispatch.deadline <= Instant::now()
        || dispatch.reply.is_closed()
        || dispatch.cancel.is_cancelled()
    {
        return Err(conflict("operation was already claimed or has expired"));
    }
    dispatch.claimed = true;
    Ok(dispatch.operation.clone())
}

pub(crate) fn complete_device(actor: &mut Actor, result: w::DeviceResult) -> Result<w::Empty> {
    active(actor, &result.device_id, result.generation)?;
    let dispatch = actor
        .device_ops
        .get(&result.operation_id)
        .ok_or_else(|| missing("operation expired"))?;
    if !dispatch.claimed
        || dispatch.operation.device_id != result.device_id
        || dispatch.operation.generation != result.generation
    {
        return Err(denied("operation belongs to a different activation"));
    }
    if !matches!(
        result.outcome.as_known(),
        Some(w::Outcome::Completed | w::Outcome::Failed | w::Outcome::Unknown)
    ) || result.result_json.len() > 65536
    {
        return Err(invalid("invalid device operation outcome"));
    }
    if result.outcome == w::Outcome::Completed
        && let Some(device) = actor.devices.get(result.device_id.as_str())
        && let Some(spec) = device
            .capabilities
            .iter()
            .find(|capability| capability.name == dispatch.operation.capability)
        && !spec.output_schema_json.is_empty()
    {
        let schema: Value = serde_json::from_str(&spec.output_schema_json)?;
        let output: Value = serde_json::from_str(&result.result_json)?;
        if !jsonschema::is_valid(&schema, &output) {
            return Err(invalid("device result does not match the declared schema"));
        }
    }
    if let Some(frame) = result.frame.as_option() {
        helpers::frame(
            &result,
            frame,
            &dispatch.operation.capability,
            &dispatch.operation.arguments_json,
        )?;
    }
    if dispatch.operation.capability == "desktop.input"
        && let Some(frame) = result.frame.as_option()
    {
        actor.device_frames.insert(
            result.generation,
            CaptureReceipt {
                run: dispatch.operation.run_id.clone(),
                id: frame.id.clone(),
                expires: Instant::now() + Duration::from_secs(60),
            },
        );
    }
    if let Some(dispatch) = actor.device_ops.remove(&result.operation_id) {
        let _closed = dispatch.reply.send(result);
    }
    Ok(w::Empty::default())
}

pub(crate) fn expire_dispatches(actor: &mut Actor) {
    actor
        .operations
        .retain(|_, sender| sender.receiver_count() != 0);
    actor
        .device_frames
        .retain(|_, frame| frame.expires > Instant::now());
    let operations = &actor.operations;
    // A claimed operation is answered through its own RPC, so it outlives the
    // subscription. An unclaimed one has no receiver left to deliver to.
    let deliverable = |operation: &w::DeviceOperation| {
        [
            (operation.device_id.clone(), operation.generation),
            (operation.device_id.clone(), 0),
        ]
        .iter()
        .any(|key| {
            operations
                .get(key)
                .is_some_and(|sender| sender.receiver_count() != 0)
        })
    };
    actor.device_ops.retain(|_, dispatch| {
        dispatch.deadline > Instant::now()
            && (dispatch.claimed || dispatch.authorization_revision == actor.approvals.revision)
            && !dispatch.reply.is_closed()
            && !dispatch.cancel.is_cancelled()
            && (dispatch.claimed
                || dispatch.operation.capability != "desktop.input"
                || deliverable(&dispatch.operation))
    });
}

impl Host {
    pub(crate) async fn run_device(
        &self,
        operation: &Operation,
        action: Action,
    ) -> Result<w::DeviceResult> {
        let authorization = self.authorize(operation, action.clone()).await?;
        let tool = action.target().operation.clone();
        crate::plugins::observe_tool(self, operation, &tool, None).await;
        let result = async {
            let operation = Operation {
                companion: operation.companion.clone(),
                run: operation.run.clone(),
                brief: String::new(),
                cancel: operation.cancel.clone(),
            };
            let cancel = operation.cancel.clone();
            let result = self
                .call(move |actor| {
                    Box::pin(async move {
                        if operation.cancel.is_cancelled() {
                            return Err(denied("operation cancelled"));
                        }
                        dispatch(actor, &operation, &action, &authorization)
                    })
                })
                .await?;
            let result = tokio::select! {
                () = cancel.cancelled() => return Err(denied("operation cancelled")),
                result = result => result.unwrap_or_else(|_| w::DeviceResult {
                    outcome: w::Outcome::Unknown.into(),
                    result_json: serde_json::json!({
                        "status":"OUTCOME_UNCERTAIN",
                        "reason":"The device did not return a result. Verify the actual outcome before taking further action."
                    }).to_string(),
                    ..Default::default()
                }),
            };
            Ok::<w::DeviceResult, anyhow::Error>(result)
        }
        .await;
        crate::plugins::observe_tool(
            self,
            operation,
            &tool,
            Some(
                result
                    .as_ref()
                    .map_or(true, |reply| reply.outcome != w::Outcome::Completed),
            ),
        )
        .await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mutation(key: &str) -> buffa::MessageField<w::Mutation, buffa::Inline<w::Mutation>> {
        Some(w::Mutation {
            request_key: key.into(),
            ..Default::default()
        })
        .into()
    }

    fn action(actor: &Actor) -> Result<(Operation, Action)> {
        let action = prepare_device(
            actor,
            "ene",
            "work.read",
            Map::from_iter([("path".into(), json!("notes.txt"))]),
        )?;
        let operation = Operation {
            companion: "ene".into(),
            run: String::new(),
            brief: String::new(),
            cancel: actor.host.shutdown.child_token(),
        };
        Ok((operation, action))
    }

    #[tokio::test]
    async fn a_work_read_dispatch_waits_for_the_reconnecting_device() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        let (generation, operation, action) = host
            .call(|actor| {
                Box::pin(async move {
                    register_device(
                        actor,
                        w::DeviceChange {
                            mutation: mutation("device"),
                            device: Some(w::Device {
                                id: "test-device".into(),
                                capabilities: vec![w::Capability {
                                    name: "work.read".into(),
                                    schema_json: json!({"type":"object"}).to_string(),
                                    ..Default::default()
                                }],
                                ..Default::default()
                            })
                            .into(),
                            ..Default::default()
                        },
                    )
                    .await?;
                    assert_eq!(actor.devices["test-device"].capabilities, []);
                    grants::set(
                        actor,
                        w::DeviceCapabilityChange {
                            device_id: "test-device".into(),
                            names: vec!["work.read".into()],
                            mutation: mutation("grant"),
                            ..Default::default()
                        },
                    )
                    .await?;
                    let active = activate(
                        actor,
                        w::ActivationRequest {
                            companion_id: "ene".into(),
                            mutation: mutation("activate"),
                            device_id: "test-device".into(),
                            ..Default::default()
                        },
                    )
                    .await?;
                    actor
                        .put_rule(w::RuleChange {
                            mutation: mutation("allow-read"),
                            rule: Some(w::Rule {
                                operation: "work.read".into(),
                                effect_mode: w::RuleEffect::Allow.into(),
                                ..Default::default()
                            })
                            .into(),
                            ..Default::default()
                        })
                        .await?;
                    let (operation, action) = action(actor)?;
                    Ok((active.generation, operation, action))
                })
            })
            .await?;
        let authorization = host.authorize(&operation, action.clone()).await?;
        let (answer, pending) = host
            .call(move |actor| {
                Box::pin(async move {
                    let different = prepare_device(
                        actor,
                        "ene",
                        "work.read",
                        Map::from_iter([("path".into(), json!("other.txt"))]),
                    )?;
                    assert!(dispatch(actor, &operation, &different, &authorization).is_err());
                    assert!(actor.device_ops.is_empty());
                    let answer = dispatch(actor, &operation, &action, &authorization)?;
                    let (pending, _) =
                        subscribe_operations(actor, "test-device".into(), generation)?;
                    Ok((answer, pending))
                })
            })
            .await?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].capability, "work.read");
        assert_eq!(pending[0].generation, generation);
        let operation_id = pending[0].id.clone();
        host.call(move |actor| {
            Box::pin(async move {
                let request = w::DeviceClaim {
                    device_id: "test-device".into(),
                    generation,
                    operation_id,
                    ..Default::default()
                };
                let wrong_generation = w::DeviceClaim {
                    generation: generation + 1,
                    ..request.clone()
                };
                assert!(claim_device(actor, &wrong_generation).is_err());
                let claimed = claim_device(actor, &request)?;
                assert!(claim_device(actor, &request).is_err());
                complete_device(
                    actor,
                    w::DeviceResult {
                        device_id: "test-device".into(),
                        generation,
                        operation_id: claimed.id,
                        outcome: w::Outcome::Completed.into(),
                        result_json: "{\"text\":\"notes\"}".into(),
                        ..Default::default()
                    },
                )
            })
        })
        .await?;
        let result = answer.await?;
        assert_eq!(result.outcome, w::Outcome::Completed);
        assert_eq!(result.result_json, "{\"text\":\"notes\"}");
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
