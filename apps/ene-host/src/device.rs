use crate::approval::ApprovalCommands as _;
use crate::plugins::ToolObservation as _;
use crate::voice::VoiceCommands as _;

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
use ene_core::policy::{Action, Target};
use ene_domain::{ClientId, CompanionId};
use ene_rpc::{self as w, event::Payload};
use serde_json::{Map, Value};
use std::time::Duration;
use tokio::{sync::oneshot, time::Instant};

pub(crate) struct CaptureReceipt {
    run: String,
    id: String,
    expires: Instant,
}

pub(crate) struct Dispatch {
    pub operation: w::DeviceOperation,
    pub device: String,
    deadline: Instant,
    claimed: bool,
    cancel: tokio_util::sync::CancellationToken,
    reply: oneshot::Sender<w::DeviceResult>,
}

pub(crate) trait DeviceCommands {
    async fn register_device(&mut self, request: w::DeviceChange) -> Result<w::Device>;
    async fn activate(&mut self, request: w::ActivationRequest) -> Result<w::Activation>;
    fn active(&self, device: &str, generation: u64) -> Result<&w::Activation>;
    fn require_device(&self, device: &str, generation: u64) -> Result<()>;
    fn prepare_device(
        &self,
        companion: &str,
        capability: &str,
        args: Map<String, Value>,
    ) -> Result<Action>;
    async fn gesture(
        &mut self,
        companion: &str,
        capability: &str,
        args: Map<String, Value>,
    ) -> Result<()>;
    fn dispatch(
        &mut self,
        operation: &Operation,
        action: &Action,
        digest: &str,
    ) -> Result<oneshot::Receiver<w::DeviceResult>>;
    fn claim_device(&mut self, request: w::DeviceClaim) -> Result<w::DeviceOperation>;
    fn complete_device(&mut self, result: w::DeviceResult) -> Result<w::Empty>;
    fn expire_dispatches(&mut self);
}

impl DeviceCommands for Actor {
    async fn register_device(&mut self, request: w::DeviceChange) -> Result<w::Device> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("register_device", &request))?;
        let mut device = request
            .device
            .into_option()
            .ok_or_else(|| invalid("device is missing"))?;
        let mut db = self.db.acquire().await?;
        let receipt: Option<w::Device> = store::replay(&mut db, &key.request_key, &hash).await?;
        if let Some(saved) = &receipt {
            device.id.clone_from(&saved.id);
            if let Some(current) = self.devices.get(saved.id.as_str()) {
                return Ok(current.clone());
            }
        } else if device.id.is_empty() {
            device.id = id();
        }
        let client = ClientId::try_from(device.id.clone())
            .map_err(|_| invalid("invalid device identifier"))?;
        if device.capabilities.len() > 32 || device.label.len() > 256 {
            return Err(invalid("invalid capability declaration"));
        }
        grants::validate(&device.capabilities)?;
        device.declared_capabilities = std::mem::take(&mut device.capabilities);
        let saved = store::get(&mut db, "device_grant", &device.id).await?;
        grants::apply(
            &mut device,
            saved.as_ref(),
            &self.device_grants,
            self.managed_device.as_ref() == Some(&client),
        );
        if receipt.is_none() {
            store::acknowledge(&mut db, &key.request_key, &hash, &device).await?;
        }
        drop(db);
        grants::update(self, client, &device);
        self.observations.retain(|companion, _| {
            self.activations
                .get(companion.as_str())
                .is_none_or(|active| active.device_id != device.id)
        });
        self.announce_snapshot().await?;
        Ok(device)
    }

    async fn activate(&mut self, request: w::ActivationRequest) -> Result<w::Activation> {
        let key = store::key(request.mutation.as_option())?;
        self.companion(&request.companion_id).await?;
        let companion_id = CompanionId::try_from(request.companion_id.clone())
            .map_err(|_| invalid("invalid companion identifier"))?;
        if !self.devices.contains_key(request.device_id.as_str()) {
            return Err(missing("device not registered"));
        }
        let hash = store::fingerprint(&("activate", &self.cursor.epoch, &request))?;
        let mut tx = self.db.begin().await?;
        if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        let previous = self.activations.get(&companion_id);
        let changed = previous.is_none_or(|active| {
            !request.only_if_unassigned && active.device_id != request.device_id
        });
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
            self.stop_speech(companion);
            crate::character::reactions::cancel_character_event(self, companion);
            self.device_ops
                .retain(|_, pending| pending.operation.companion_id != *companion);
            self.approvals.retain(|_, pending| {
                pending.card.companion_id != *companion || pending.card.device_id.is_empty()
            });
            self.observations.remove(companion);
            self.activations.insert(companion_id, activated.clone());
            self.emit(Payload::Activation(Box::new(activated.clone())));
            self.announce_snapshot().await?;
        }
        Ok(activated)
    }

    fn active(&self, device: &str, generation: u64) -> Result<&w::Activation> {
        if !self.devices.contains_key(device) {
            return Err(denied("device is not registered"));
        }
        self.activations
            .values()
            .find(|active| active.device_id == device && active.generation == generation)
            .ok_or_else(|| denied("device is not active"))
    }

    fn require_device(&self, device: &str, generation: u64) -> Result<()> {
        if generation == 0 && self.devices.contains_key(device) {
            return Ok(());
        }
        self.active(device, generation).map(|_| ())
    }

    fn prepare_device(
        &self,
        companion: &str,
        capability: &str,
        args: Map<String, Value>,
    ) -> Result<Action> {
        let active = self
            .activations
            .get(companion)
            .ok_or_else(|| missing("no active device"))?;
        let device = self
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

    async fn gesture(
        &mut self,
        companion: &str,
        capability: &str,
        args: Map<String, Value>,
    ) -> Result<()> {
        if let Some(name) = args.get("name").and_then(Value::as_str)
            && (name.is_empty() || name.len() > 128)
        {
            return Err(invalid("invalid gesture"));
        }
        let action = self.prepare_device(companion, capability, args)?;
        let operation = Operation {
            companion: companion.to_owned(),
            run: String::new(),
            brief: "Express the current response".into(),
            cancel: self.host.shutdown.child_token(),
        };
        let host = self.host.clone();
        self.jobs.spawn(async move {
            let _result = host.run_device(&operation, action).await;
        });
        Ok(())
    }

    fn dispatch(
        &mut self,
        operation: &Operation,
        action: &Action,
        digest: &str,
    ) -> Result<oneshot::Receiver<w::DeviceResult>> {
        self.check_operation(&operation.companion, &operation.run, action)?;
        action.verify(digest)?;
        let candidate = self.prepare_device(
            &operation.companion,
            &action.target().operation,
            action.arguments().clone(),
        )?;
        candidate.verify(digest)?;
        let Some((device, generation)) = &action.target().device else {
            return Err(invalid("device binding required"));
        };
        if action.target().operation == "desktop.input" {
            if operation.run.is_empty()
                || self.device_ops.values().any(|pending| {
                    pending.device == *device && pending.operation.capability == "desktop.input"
                })
            {
                return Err(conflict(
                    "another screen operation is in progress or a work run is missing",
                ));
            }
            if action.arguments().get("action").and_then(Value::as_str) != Some("screenshot")
                && !self.device_frames.get(generation).is_some_and(|frame| {
                    frame.run == operation.run
                        && frame.expires > Instant::now()
                        && action.arguments().get("frame_id").and_then(Value::as_str)
                            == Some(&frame.id)
                })
            {
                return Err(conflict("capture a fresh screenshot for this work run"));
            }
            self.device_frames.remove(generation);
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
        self.device_ops.insert(
            operation.id.clone(),
            Dispatch {
                operation: operation.clone(),
                device: device.clone(),
                deadline: Instant::now() + Duration::from_secs(180),
                claimed: false,
                cancel,
                reply,
            },
        );
        if self.operations.send(operation.clone()).is_err()
            && operation.capability == "desktop.input"
        {
            // Interactive input is bound to a fresh screen frame, so a
            // disconnected device cannot run it later. Every other capability
            // stays queued for the reconnect replay until the deadline.
            self.device_ops.remove(&operation.id);
            return Err(conflict("the active device is not connected"));
        }
        Ok(receive)
    }

    fn claim_device(&mut self, request: w::DeviceClaim) -> Result<w::DeviceOperation> {
        self.active(&request.device_id, request.generation)?;
        let dispatch = self
            .device_ops
            .get_mut(&request.operation_id)
            .ok_or_else(|| missing("operation expired"))?;
        if dispatch.device != request.device_id
            || dispatch.operation.generation != request.generation
        {
            return Err(denied("operation belongs to a different activation"));
        }
        if dispatch.claimed
            || dispatch.deadline <= Instant::now()
            || dispatch.reply.is_closed()
            || dispatch.cancel.is_cancelled()
        {
            return Err(conflict("operation was already claimed or has expired"));
        }
        dispatch.claimed = true;
        Ok(dispatch.operation.clone())
    }

    fn complete_device(&mut self, result: w::DeviceResult) -> Result<w::Empty> {
        self.active(&result.device_id, result.generation)?;
        let dispatch = self
            .device_ops
            .get(&result.operation_id)
            .ok_or_else(|| missing("operation expired"))?;
        if !dispatch.claimed
            || dispatch.device != result.device_id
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
            && let Some(device) = self.devices.get(result.device_id.as_str())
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
            self.device_frames.insert(
                result.generation,
                CaptureReceipt {
                    run: dispatch.operation.run_id.clone(),
                    id: frame.id.clone(),
                    expires: Instant::now() + Duration::from_secs(60),
                },
            );
        }
        if let Some(dispatch) = self.device_ops.remove(&result.operation_id) {
            let _closed = dispatch.reply.send(result);
        }
        Ok(w::Empty::default())
    }

    fn expire_dispatches(&mut self) {
        self.device_frames
            .retain(|_, frame| frame.expires > Instant::now());
        self.device_ops.retain(|_, dispatch| {
            dispatch.deadline > Instant::now()
                && !dispatch.reply.is_closed()
                && !dispatch.cancel.is_cancelled()
        });
    }
}

impl Host {
    pub(crate) async fn run_device(
        &self,
        operation: &Operation,
        action: Action,
    ) -> Result<w::DeviceResult> {
        let digest = self.authorize(operation, action.clone()).await?;
        let tool = action.target().operation.clone();
        self.observe_tool(operation, &tool, None).await;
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
                        actor.dispatch(&operation, &action, &digest)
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
        self.observe_tool(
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
        let action = actor.prepare_device(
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
        std::fs::create_dir_all(root.path().join("conversations"))?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        let (generation, answer) = host
            .call(|actor| {
                Box::pin(async move {
                    actor
                        .register_device(w::DeviceChange {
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
                        })
                        .await?;
                    assert_eq!(
                        actor.devices["test-device"].capabilities,
                        [] as [w::Capability; 0]
                    );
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
                    let active = actor
                        .activate(w::ActivationRequest {
                            companion_id: "ene".into(),
                            mutation: mutation("activate"),
                            device_id: "test-device".into(),
                            ..Default::default()
                        })
                        .await?;
                    let (operation, action) = action(actor)?;
                    let digest = action.digest()?;
                    // No `Operations` stream is connected, so nothing hears the
                    // broadcast; the dispatch must stay queued instead of failing.
                    let answer = actor.dispatch(&operation, &action, &digest)?;
                    assert_eq!(actor.device_ops.len(), 1);
                    Ok((active.generation, answer))
                })
            })
            .await?;
        // The device reconnects and `ClientService/Operations` replays what is
        // still pending for it.
        let pending = host
            .call(move |actor| {
                Box::pin(async move {
                    actor.require_device("test-device", generation)?;
                    Ok(actor
                        .device_ops
                        .values()
                        .filter(|pending| pending.device == "test-device")
                        .map(|pending| pending.operation.clone())
                        .collect::<Vec<_>>())
                })
            })
            .await?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].capability, "work.read");
        assert_eq!(pending[0].generation, generation);
        let operation_id = pending[0].id.clone();
        let claim = host
            .call(move |actor| {
                Box::pin(async move {
                    actor.claim_device(w::DeviceClaim {
                        device_id: "test-device".into(),
                        generation,
                        operation_id,
                        ..Default::default()
                    })
                })
            })
            .await?;
        host.call(move |actor| {
            Box::pin(async move {
                actor.complete_device(w::DeviceResult {
                    device_id: "test-device".into(),
                    generation,
                    operation_id: claim.id,
                    outcome: w::Outcome::Completed.into(),
                    result_json: "{\"text\":\"notes\"}".into(),
                    ..Default::default()
                })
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

    #[tokio::test]
    async fn interactive_input_fails_when_the_device_is_disconnected() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("conversations"))?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        let refused = host
            .call(|actor| {
                Box::pin(async move {
                    actor
                        .register_device(w::DeviceChange {
                            mutation: mutation("device"),
                            device: Some(w::Device {
                                id: "test-display".into(),
                                capabilities: vec![w::Capability {
                                    name: "desktop.input".into(),
                                    schema_json: json!({"type":"object"}).to_string(),
                                    ..Default::default()
                                }],
                                ..Default::default()
                            })
                            .into(),
                            ..Default::default()
                        })
                        .await?;
                    grants::set(
                        actor,
                        w::DeviceCapabilityChange {
                            device_id: "test-display".into(),
                            names: vec!["desktop.input".into()],
                            mutation: mutation("grant"),
                            ..Default::default()
                        },
                    )
                    .await?;
                    actor
                        .activate(w::ActivationRequest {
                            companion_id: "ene".into(),
                            mutation: mutation("activate"),
                            device_id: "test-display".into(),
                            ..Default::default()
                        })
                        .await?;
                    let action = actor.prepare_device(
                        "ene",
                        "desktop.input",
                        Map::from_iter([("action".into(), json!("click"))]),
                    )?;
                    let operation = Operation {
                        companion: "ene".into(),
                        run: String::new(),
                        brief: String::new(),
                        cancel: actor.host.shutdown.child_token(),
                    };
                    let digest = action.digest()?;
                    // Interactive input is bound to a fresh frame, so it fails
                    // rather than waiting for a device that is not connected.
                    let refused = actor.dispatch(&operation, &action, &digest).is_err();
                    assert!(actor.device_ops.is_empty());
                    Ok(refused)
                })
            })
            .await?;
        assert!(refused);
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
