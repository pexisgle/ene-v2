use crate::{
    actor::{Actor, Host},
    approval::Operation,
    error::ApiError,
};
use anyhow::{Context as _, Result};
use connectrpc::ErrorCode;
use ene_core::policy::{Action, Effect, Target};
use ene_rpc::{self as w, event::Payload, model_selection::Role};

async fn start(path: &std::path::Path) -> Result<(Host, tokio::task::JoinHandle<()>)> {
    Actor::start(path.to_owned()).await
}

pub(crate) fn body_operation_stream(
    actor: &mut Actor,
) -> Result<tokio::sync::broadcast::Receiver<w::DeviceOperation>> {
    let id = "desktop".to_owned();
    actor.devices.insert(
        ene_core::id::ClientId::try_from(id.clone())?,
        w::Device {
            id: id.clone(),
            capabilities: vec![w::Capability {
                name: "body.motion".into(),
                schema_json: "{}".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    actor.activations.insert(
        ene_core::id::CompanionId::try_from("ene".to_owned())?,
        w::Activation {
            companion_id: "ene".into(),
            device_id: id.clone(),
            generation: 1,
            ..Default::default()
        },
    );
    let (_, rx) = crate::device::subscribe_operations(actor, id, 1)?;
    Ok(rx)
}

fn mutation(
    key: &str,
    revision: i64,
) -> buffa::MessageField<w::Mutation, buffa::Inline<w::Mutation>> {
    Some(w::Mutation {
        request_key: key.into(),
        revision,
        ..Default::default()
    })
    .into()
}

fn applied_memory(result: w::MemoryChangeResult) -> w::Memory {
    assert_eq!(result.status, w::memory_change_result::Status::Applied);
    result.memory.into_option().expect("applied memory")
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires an unlocked, isolated Linux Secret Service"]
async fn host_restarts_after_using_the_native_credential_store() -> Result<()> {
    let root = tempfile::tempdir()?;
    let account = crate::actor::id();
    let (host, running) = start(root.path()).await?;
    host.call({
        let account = account.clone();
        let secret = Some("fixture-secret".into());
        move |actor| Box::pin(actor.models.write_credential(account, secret))
    })
    .await?;
    host.shutdown.cancel();
    running.await?;

    let (host, running) = start(root.path()).await?;
    let value = tokio::task::spawn_blocking({
        let account = account.clone();
        move || crate::keyring::entry(&account)?.get_password()
    })
    .await??;
    host.call(move |actor| Box::pin(actor.models.write_credential(account, None)))
        .await?;
    host.shutdown.cancel();
    running.await?;
    assert_eq!(value, "fixture-secret");
    Ok(())
}

#[tokio::test]
async fn accepted_chat_is_replayed_after_restart() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let request = w::SendRequest {
        companion_id: "ene".into(),
        text: "最初の発話".into(),
        mutation: mutation("chat-key", 0),
        ..Default::default()
    };
    let initial = host
        .call({
            let request = request.clone();
            move |actor| Box::pin(actor.send(request))
        })
        .await?;
    host.shutdown.cancel();
    running.await?;
    let (host, running) = start(root.path()).await?;
    let replay = host
        .call({
            let request = request.clone();
            move |actor| Box::pin(actor.send(request))
        })
        .await?;
    assert_eq!(replay.id, initial.id);
    let error = host
        .call(move |actor| {
            Box::pin(actor.send(w::SendRequest {
                text: "別の発話".into(),
                ..request
            }))
        })
        .await
        .expect_err("same key with different content conflicts");
    assert_eq!(
        error.downcast_ref::<ApiError>().map(|error| error.0),
        Some(ErrorCode::Aborted)
    );
    let history = host
        .call(|actor| {
            Box::pin(actor.history(w::HistoryRequest {
                companion_id: "ene".into(),
                limit: 30,
                ..Default::default()
            }))
        })
        .await?;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].text, "最初の発話");
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn forgotten_memory_stays_searchable_and_erasure_removes_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let memory = host
        .call(|actor| {
            Box::pin(crate::memory::change_memory(
                actor,
                w::MemoryChange {
                    mutation: mutation("remember", 0),
                    operation: w::memory_change::Operation::Remember.into(),
                    memory: Some(w::Memory {
                        companion_id: "ene".into(),
                        text: "Hiking in alpine forests".into(),
                        importance: 10,
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                },
            ))
        })
        .await?;
    let memory = applied_memory(memory);
    let forgotten = host
        .call(move |actor| {
            Box::pin(crate::memory::change_memory(
                actor,
                w::MemoryChange {
                    mutation: mutation("forget", memory.revision),
                    operation: w::memory_change::Operation::Forget.into(),
                    memory: Some(memory).into(),
                    ..Default::default()
                },
            ))
        })
        .await?;
    let forgotten = applied_memory(forgotten);
    let implicit = host
        .call(|actor| Box::pin(crate::memory::recall(actor, "ene", "alpine")))
        .await?;
    let explicit = search(&host, "alpine").await?;
    assert_eq!(implicit, [] as [ene_rpc::Memory; 0]);
    assert_eq!(explicit.items.len(), 1);
    host.call(move |actor| {
        Box::pin(crate::memory::change_memory(
            actor,
            w::MemoryChange {
                mutation: mutation("erase", forgotten.revision),
                operation: w::memory_change::Operation::Erase.into(),
                memory: Some(forgotten).into(),
                ..Default::default()
            },
        ))
    })
    .await?;
    let explicit = search(&host, "alpine").await?;
    assert_eq!(explicit.items, [] as [ene_rpc::Memory; 0]);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn retrying_remember_after_erasure_returns_a_durable_tombstone() -> Result<()> {
    use w::memory_change::Operation;
    use w::memory_change_result::Status;

    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let remember = w::MemoryChange {
        mutation: mutation("remember-erased", 0),
        operation: Operation::Remember.into(),
        memory: Some(w::Memory {
            companion_id: "ene".into(),
            text: "A private detail about wildflowers".into(),
            importance: 6,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    host.call({
        let request = remember.clone();
        move |actor| {
            Box::pin(async move {
                let memory = applied_memory(crate::memory::change_memory(actor, request).await?);
                let erased = crate::memory::change_memory(
                    actor,
                    w::MemoryChange {
                        mutation: mutation("erase-remembered", memory.revision),
                        operation: Operation::Erase.into(),
                        memory: Some(memory).into(),
                        ..Default::default()
                    },
                )
                .await?;
                assert_eq!(erased.status, Status::Erased);
                assert!(erased.memory.as_option().is_none());
                Ok(())
            })
        }
    })
    .await?;
    host.shutdown.cancel();
    running.await?;

    let (host, running) = start(root.path()).await?;
    host.call(move |actor| Box::pin(async move {
        let stored = sqlx::query_as::<_, (bool, Option<String>, Option<String>)>(
            "SELECT erased,fingerprint,response FROM receipts WHERE key='remember-erased'",
        ).fetch_one(&actor.db).await?;
        assert_eq!(stored, (true, None, None));
        let mut events = actor.events.subscribe();
        let replay = crate::memory::change_memory(actor, remember).await?;
        assert_eq!(replay.status, Status::Erased);
        assert!(replay.memory.as_option().is_none());
        assert!(matches!(
            events.try_recv()?.payload,
            Some(Payload::Notice(note)) if note.memory_status == Status::Erased && note.text.is_empty()
        ));
        Ok(())
    })).await?;
    assert_eq!(search(&host, "wildflowers").await?.items, []);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn assessed_approval_accepts_only_its_digest_and_a_one_time_choice() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let mut events = host
        .call(|actor| {
            Box::pin(async {
                actor
                    .put_rule(w::RuleChange {
                        mutation: mutation("assess-note", 0),
                        rule: Some(w::Rule {
                            operation: "write_note".into(),
                            effect_mode: w::RuleEffect::AskLlm.into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                Ok(actor.events.subscribe())
            })
        })
        .await?;
    let target = Target {
        receiver: "fixture".into(),
        revision: "rev1".into(),
        operation: "write_note".into(),
        effect: Effect::Write,
        device: None,
    };
    let action = Action::new(
        target,
        serde_json::from_value(serde_json::json!({"text":"a note"}))?,
    )?;
    let digest = action.digest()?;
    let confirmation = tokio::spawn({
        let host = host.clone();
        async move {
            let run = Operation {
                companion: "ene".into(),
                run: String::new(),
                brief: "write a note".into(),
                cancel: host.shutdown.child_token(),
            };
            host.authorize(&run, action).await
        }
    });
    let card = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let event = events.recv().await?;
            if let Some(Payload::Approval(card)) = event.payload {
                break Ok::<_, anyhow::Error>(card);
            }
        }
    })
    .await??;
    assert_eq!(card.digest, digest);
    assert!(!card.standing_allowed);
    let request = w::ApprovalAnswer {
        mutation: mutation("answer", 0),
        id: card.id,
        choice: w::approval_answer::Choice::Allow.into(),
        digest: digest.clone(),
        ..Default::default()
    };
    let error = host
        .call({
            let request = request.clone();
            move |actor| {
                Box::pin(crate::approval::answer(
                    actor,
                    w::ApprovalAnswer {
                        digest: "modified".into(),
                        ..request
                    },
                ))
            }
        })
        .await
        .expect_err("the changed digest must not consume the card");
    assert_eq!(
        error.downcast_ref::<ApiError>().map(|error| error.0),
        Some(ErrorCode::Aborted)
    );
    assert!(!confirmation.is_finished());
    let standing = w::ApprovalAnswer {
        choice: w::approval_answer::Choice::AlwaysAllow.into(),
        ..request.clone()
    };
    let refused = host
        .call(move |actor| Box::pin(crate::approval::answer(actor, standing)))
        .await
        .expect_err("a standing allow cannot override a saved assessment rule");
    assert_eq!(
        refused.downcast_ref::<ApiError>().map(|error| error.0),
        Some(ErrorCode::PermissionDenied)
    );
    host.call(move |actor| Box::pin(crate::approval::answer(actor, request)))
        .await?;
    assert_eq!(confirmation.await??.digest, digest);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn recreated_rule_rejects_the_previous_revision_for_updates_and_deletes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async {
            let change = |key, revision, mode: w::RuleEffect| w::RuleChange {
                mutation: mutation(key, revision),
                rule: Some(w::Rule {
                    operation: "work.read".into(),
                    effect_mode: mode.into(),
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            };
            let old = actor
                .put_rule(change("create", 0, w::RuleEffect::Allow))
                .await?;
            let delete = |key| w::DeleteRequest {
                mutation: mutation(key, old.revision),
                id: old.id.clone(),
                ..Default::default()
            };
            actor.delete_record("rule", delete("delete")).await?;
            let replacement = actor
                .put_rule(change("recreate", 0, w::RuleEffect::Deny))
                .await?;
            assert_eq!(old.id, replacement.id);
            assert_ne!(old.revision, replacement.revision);
            let stale_update = actor
                .put_rule(change("stale-update", old.revision, w::RuleEffect::Allow))
                .await
                .expect_err("stale update");
            let stale_delete = actor
                .delete_record("rule", delete("stale-delete"))
                .await
                .expect_err("stale delete");
            for error in [stale_update, stale_delete] {
                assert_eq!(
                    error.downcast_ref::<ApiError>().map(|e| e.0),
                    Some(ErrorCode::Aborted)
                );
            }
            assert_eq!(actor.settings().await?.rules, [replacement]);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn a_saved_confirmation_rule_rejects_an_earlier_authorization_at_dispatch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let (rule, action) = host
        .call(|actor| {
            Box::pin(async {
                seed_dialogue_activation(actor).await?;
                let rule = actor
                    .put_rule(w::RuleChange {
                        mutation: mutation("allow-before-dispatch", 0),
                        rule: Some(w::Rule {
                            operation: "eye.watch".into(),
                            effect_mode: w::RuleEffect::RULE_EFFECT_ALLOW.into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                let action =
                    crate::device::prepare_device(actor, "ene", "eye.watch", Default::default())?;
                Ok((rule, action))
            })
        })
        .await?;
    let operation = Operation {
        companion: "ene".into(),
        run: String::new(),
        brief: "watch the active window".into(),
        cancel: host.shutdown.child_token(),
    };
    let authorization = host.authorize(&operation, action.clone()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            let rule = actor
                .put_rule(w::RuleChange {
                    mutation: mutation("confirm-before-dispatch", rule.revision),
                    rule: Some(w::Rule {
                        effect_mode: w::RuleEffect::RULE_EFFECT_CONFIRM.into(),
                        ..rule
                    })
                    .into(),
                    ..Default::default()
                })
                .await?;
            assert_eq!(
                crate::approval::evaluate(&action, &w::Policy::default(), &[rule])?,
                ene_core::policy::Gate::Card {
                    standing_allowed: false
                }
            );
            let error = crate::device::dispatch(actor, &operation, &action, &authorization)
                .expect_err("the new rule requires a card");
            assert_eq!(
                error.downcast_ref::<ApiError>().map(|error| error.0),
                Some(ErrorCode::Aborted)
            );
            assert!(actor.device_ops.is_empty());
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn stopping_dialogue_removes_its_pending_approval_and_publishes_the_snapshot() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| Box::pin(async {
        let generation = seed_dialogue_activation(actor).await?;
        let cancel = actor.host.shutdown.child_token();
        actor.conversations.turns.insert("ene".into(), crate::actor::Turn {
            id: "dialogue".into(),
            cancel: cancel.clone(),
            partial_text: String::new(),
        });
        let action = Action::new(Target {
            receiver: "fixture-desktop".into(),
            revision: "fixture".into(),
            operation: "body.plugin.fixture".into(),
            effect: Effect::Execute,
            device: Some(("fixture-desktop".into(), generation)),
        }, Default::default())?;
        let (pending, _) = crate::approval::approval_stage(actor, Operation {
            companion: "ene".into(),
            run: "dialogue".into(),
            brief: "play a gesture".into(),
            cancel: cancel.clone(),
        }, action, 0, false).await?;
        assert_eq!(actor.snapshot().await?.approvals.len(), 1);
        let mut events = actor.events.subscribe();
        actor.stop_chat(w::StopRequest {
            id: "ene".into(),
            mutation: mutation("stop-dialogue", 0),
            ..Default::default()
        }).await?;
        assert!(cancel.is_cancelled());
        assert!(actor.approvals.pending.is_empty());
        assert!(matches!(
            pending.expect("approval receiver").try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(event.payload, Some(Payload::Snapshot(snapshot)) if snapshot.approvals.is_empty())
        }));
        Ok(())
    })).await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

fn streamed_reply_router(
    body: std::sync::Arc<std::sync::Mutex<serde_json::Value>>,
) -> axum::Router {
    use axum::{Router, routing::post};

    Router::new().route(
        "/v1/chat/completions",
        post(
            move |axum::Json(request): axum::Json<serde_json::Value>| {
                let capture = body.clone();
                async move {
                    *capture.lock().expect("recorded model request") = request;
                    (
                        [("content-type", "text/event-stream")],
                        concat!(
                            "data: {\"id\":\"reply-1\",\"object\":\"chat.completion.chunk\",\"created\":1,",
                            "\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",",
                            "\"content\":\"The streamed companion reply\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"reply-1\",\"object\":\"chat.completion.chunk\",\"created\":1,",
                            "\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        ),
                    )
                }
            },
        ),
    )
}

async fn seed_models(
    actor: &mut Actor,
    endpoint: String,
    roles: &[Role],
    image_input: Option<bool>,
) -> Result<w::Companion> {
    let connection = actor
        .put_connection(w::ConnectionChange {
            mutation: mutation("provider", 0),
            connection: Some(w::Connection {
                name: "fixture".into(),
                endpoint,
                enabled: true,
                kind: w::ProviderKind::Plugin.into(),
                plugin_id: "openai-compatible".into(),
                entrypoint: "models".into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    let mut companion = actor.companion("ene").await?;
    companion
        .models
        .extend(roles.iter().map(|&role| w::ModelSelection {
            role: role.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
            image_input,
            ..Default::default()
        }));
    actor
        .put_companion(w::CompanionChange {
            mutation: mutation("companion", companion.revision),
            companion: Some(companion).into(),
            ..Default::default()
        })
        .await
}

/// Points the companion's dialogue model at the streaming fixture and pins one
/// memory that must reach the prompt but never the journal.
async fn seed_streamed_dialogue(actor: &mut Actor, endpoint: String) -> Result<()> {
    seed_models(actor, endpoint, &[Role::Dialogue], None).await?;
    crate::memory::change_memory(
        actor,
        w::MemoryChange {
            mutation: mutation("secret-memory", 0),
            operation: w::memory_change::Operation::Remember.into(),
            memory: Some(w::Memory {
                companion_id: "ene".into(),
                text: "pinned memory for this prompt only".into(),
                importance: 10,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// Registers the desktop fixture, activates the companion on it, and publishes the
/// first perception. Returns the generation that perception carried.
async fn seed_dialogue_activation(actor: &mut Actor) -> Result<u64> {
    crate::device::register_device(
        actor,
        w::DeviceChange {
            mutation: mutation("dialogue-device", 0),
            device: Some(w::Device {
                id: "fixture-desktop".into(),
                eyes_enabled: true,
                capabilities: vec![w::Capability {
                    name: "eye.watch".into(),
                    schema_json: r#"{"type":"object"}"#.into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
    )
    .await?;
    crate::device::grants::set(
        actor,
        w::DeviceCapabilityChange {
            device_id: "fixture-desktop".into(),
            names: vec!["eye.watch".into()],
            mutation: mutation("grant-eyes", 0),
            ..Default::default()
        },
    )
    .await?;
    let active = crate::device::activate(
        actor,
        w::ActivationRequest {
            companion_id: "ene".into(),
            mutation: mutation("dialogue-active", 0),
            device_id: "fixture-desktop".into(),
            ..Default::default()
        },
    )
    .await?;
    crate::device::perception::perception(
        actor,
        w::Perception {
            device_id: active.device_id,
            generation: active.generation,
            observation: "foreground fixture only".into(),
            interpretation: "fixture interpretation".into(),
            ..Default::default()
        },
    )
    .await?;
    Ok(active.generation)
}

async fn wait_for_observation(host: &Host) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        while !host
            .call(|actor| {
                Box::pin(async {
                    Ok(actor
                        .observations
                        .get("ene")
                        .is_some_and(|current| current.value.is_some()))
                })
            })
            .await?
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(())
}

async fn collect_streamed_reply(
    events: &mut tokio::sync::broadcast::Receiver<w::Event>,
) -> Result<(String, String)> {
    let reply = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let mut delta = String::new();
        loop {
            match events.recv().await?.payload {
                Some(Payload::Delta(part)) => delta.push_str(&part.text),
                Some(Payload::Message(message)) if message.role == w::message::Role::Assistant => {
                    break Ok::<_, anyhow::Error>((message.text, delta));
                }
                Some(Payload::Turn(turn)) if turn.outcome == w::Outcome::Failed => {
                    anyhow::bail!("model turn failed")
                }
                _ => {}
            }
        }
    })
    .await??;
    Ok(reply)
}

#[tokio::test]
async fn dialogue_uses_streamed_reply_and_keeps_dynamic_text_out_of_the_journal() -> Result<()> {
    use std::sync::{Arc, Mutex};

    let body = Arc::new(Mutex::new(serde_json::Value::Null));
    let router = streamed_reply_router(body.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let mut events = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, endpoint).await?;
                Ok(actor.events.subscribe())
            })
        })
        .await?;
    let generation = host
        .call(|actor| Box::pin(async move { seed_dialogue_activation(actor).await }))
        .await?;
    wait_for_observation(&host).await?;
    host.call(|actor| {
        Box::pin(actor.send(w::SendRequest {
            mutation: mutation("dialogue", 0),
            companion_id: "ene".into(),
            text: "Hello".into(),
            ..Default::default()
        }))
    })
    .await?;
    let (reply, delta) = collect_streamed_reply(&mut events).await?;
    assert_eq!(reply, "The streamed companion reply");
    assert_eq!(reply, delta);
    let actual = body.lock().expect("captured request").to_string();
    assert!(actual.contains("pinned memory for this prompt only"));
    assert!(actual.contains("[Current context]"));
    assert!(actual.contains("foreground fixture only"));
    assert!(actual.contains("fixture interpretation"));
    let journal = host
        .call(|actor| {
            let db = actor.db.clone();
            Box::pin(async move {
                let texts: Vec<String> = sqlx::query_scalar(
                    "SELECT text FROM conversation_messages WHERE companion_id = 'ene'",
                )
                .fetch_all(&db)
                .await?;
                Ok(texts.join("\n"))
            })
        })
        .await?;
    assert!(!journal.contains("pinned memory for this prompt only"));
    assert!(!journal.contains("[Current context]"));
    assert!(!journal.contains("foreground fixture only"));
    host.call(move |actor| {
        Box::pin(async move {
            crate::device::perception::perception(
                actor,
                w::Perception {
                    device_id: "fixture-desktop".into(),
                    generation,
                    ..Default::default()
                },
            )
            .await?;
            assert!(
                actor
                    .observations
                    .get("ene")
                    .is_none_or(|current| current.value.is_none())
            );
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    fixture.abort();
    Ok(())
}

fn reflection(
    summary: &str,
    facts: Vec<ene_core::mind::Fact>,
    mind: Option<ene_core::mind::MindPatch>,
) -> ene_core::mind::Reflection {
    ene_core::mind::Reflection {
        summary: summary.into(),
        facts,
        mind,
        cited_memories: Vec::new(),
    }
}

fn fact(text: &str, importance: u8, supersedes: Option<&str>) -> ene_core::mind::Fact {
    ene_core::mind::Fact {
        text: text.into(),
        importance,
        shared: false,
        supersedes: supersedes.map(str::to_owned),
    }
}

fn query(companion_id: &str, text: &str) -> w::MemoryQuery {
    w::MemoryQuery {
        companion_id: companion_id.into(),
        query: text.into(),
        limit: 20,
        ..Default::default()
    }
}

async fn search(host: &Host, text: &str) -> Result<w::Memories> {
    host.search_memories(query("ene", text), &host.shutdown)
        .await
}

#[tokio::test]
async fn dialogue_rechecks_lexical_memories_after_an_embedding_failure() -> Result<()> {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    let body = Arc::new(Mutex::new(serde_json::Value::Null));
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let router = streamed_reply_router(body.clone()).route(
        "/v1/embeddings",
        axum::routing::post({
            let (started, release) = (started.clone(), release.clone());
            move |axum::Json(request): axum::Json<serde_json::Value>| {
                let (started, release) = (started.clone(), release.clone());
                async move {
                    if request["input"] == "Hello" || request["input"][0] == "Hello" {
                        started.notify_one();
                        release.notified().await;
                    }
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let mut events = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, endpoint).await?;
                let mut companion = actor.companion("ene").await?;
                companion.models.push(w::ModelSelection {
                    role: w::model_selection::Role::Embedding.into(),
                    ..companion.models[0].clone()
                });
                actor
                    .put_companion(w::CompanionChange {
                        mutation: mutation("embedding-role", companion.revision),
                        companion: Some(companion).into(),
                        ..Default::default()
                    })
                    .await?;
                let events = actor.events.subscribe();
                actor
                    .send(w::SendRequest {
                        mutation: mutation("dialogue", 0),
                        companion_id: "ene".into(),
                        text: "Hello".into(),
                        ..Default::default()
                    })
                    .await?;
                Ok(events)
            })
        })
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let memory = crate::memory::recall(actor, "ene", "Hello")
                .await?
                .pop()
                .context("pinned memory missing")?;
            crate::memory::change_memory(
                actor,
                w::MemoryChange {
                    mutation: mutation("erase", memory.revision),
                    operation: w::memory_change::Operation::Erase.into(),
                    memory: Some(memory).into(),
                    ..Default::default()
                },
            )
            .await?;
            Ok(())
        })
    })
    .await?;
    release.notify_one();
    collect_streamed_reply(&mut events).await?;
    let prompt = body.lock().unwrap().to_string();
    assert!(prompt.contains("Hello"));
    assert!(!prompt.contains("pinned memory for this prompt only"));
    host.shutdown.cancel();
    running.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn emergency_stop_completes_while_memory_search_waits_for_the_provider() -> Result<()> {
    use axum::{Json, Router, http::StatusCode, routing::post};
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Notify;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Router::new()
        .route(
            "/v1/embeddings",
            post({
                let (started, release) = (started.clone(), release.clone());
                move |Json(request): Json<serde_json::Value>| {
                    let (started, release) = (started.clone(), release.clone());
                    async move {
                        if request["input"] == "pinned memory"
                            || request["input"][0] == "pinned memory"
                        {
                            started.notify_one();
                            release.notified().await;
                        }
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(std::future::pending::<StatusCode>),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let provider = tokio::spawn(async move { axum::serve(listener, provider).await });
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let receipt = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, endpoint).await?;
                let mut companion = actor.companion("ene").await?;
                companion.models.push(w::ModelSelection {
                    role: w::model_selection::Role::Embedding.into(),
                    ..companion.models[0].clone()
                });
                actor
                    .put_companion(w::CompanionChange {
                        mutation: mutation("embedding-companion", companion.revision),
                        companion: Some(companion).into(),
                        ..Default::default()
                    })
                    .await?;
                actor
                    .send_work(w::WorkInput {
                        companion_id: "ene".into(),
                        instruction: "summarize the notes".into(),
                        mutation: mutation("start-work", 0),
                        ..Default::default()
                    })
                    .await
            })
        })
        .await?;
    let search = tokio::spawn({
        let host = host.clone();
        async move { search(&host, "pinned memory").await }
    });
    tokio::time::timeout(Duration::from_secs(3), started.notified()).await?;
    tokio::time::timeout(
        Duration::from_secs(3),
        host.call(move |actor| {
            Box::pin(async move {
                let active = actor.snapshot().await?.work;
                assert_eq!(active.len(), 1);
                assert_eq!(active[0].runs[0].outcome, w::Outcome::Running);
                assert_eq!(active[0].runs[0].instruction, "");
                actor
                    .stop_work(w::StopRequest {
                        id: receipt.session_id.clone(),
                        mutation: mutation("emergency-stop", 0),
                        ..Default::default()
                    })
                    .await?;
                assert_eq!(actor.snapshot().await?.work, []);
                let mut db = actor.db.acquire().await?;
                let saved: w::WorkSession = crate::store::get(&mut db, "work", &receipt.session_id)
                    .await?
                    .context("saved work missing")?;
                assert_eq!(saved.runs[0].outcome, w::Outcome::Stopped);
                assert_eq!(saved.runs[0].instruction, "summarize the notes");
                Ok(())
            })
        }),
    )
    .await??;
    assert!(!search.is_finished());
    release.notify_one();
    assert_eq!(search.await??.items.len(), 1);
    host.shutdown.cancel();
    running.await?;
    provider.abort();
    Ok(())
}

async fn seed_journal(actor: &mut Actor, companion_id: &str, count: usize) -> Result<()> {
    let journal = actor.journal(companion_id).await?;
    for index in 0..count {
        journal
            .append(ene_core::mind::Record::Entry {
                message: ene_core::mind::Message {
                    id: format!("msg-{index}"),
                    turn_id: format!("turn-{index}"),
                    role: ene_core::mind::Role::User,
                    text: format!("entry {index}"),
                    time: 1_700_000_000 + index as i64,
                },
                receipt: None,
            })
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn history_pages_cross_the_resident_boundary_without_skipping_positions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async {
            seed_journal(actor, "ene", 150).await?;
            actor
                .journal("ene")
                .await?
                .append(ene_core::mind::Record::Summary(ene_core::mind::Summary {
                    through: 130,
                    text: "summary".into(),
                }))
                .await?;
            let mut before = 0;
            for (limit, first, last, next) in [
                (70, 81, 150, 81),
                (30, 51, 80, 51),
                (40, 11, 50, 11),
                (40, 1, 10, 0),
            ] {
                let page = actor
                    .history(w::HistoryRequest {
                        companion_id: "ene".into(),
                        before,
                        limit,
                        ..Default::default()
                    })
                    .await?;
                assert_eq!(page.next_before, next);
                let positions = page
                    .messages
                    .iter()
                    .map(|message| message.position)
                    .collect::<Vec<_>>();
                assert_eq!(positions, (first..=last).collect::<Vec<_>>());
                for message in page.messages {
                    assert_eq!(message.text, format!("entry {}", message.position - 1));
                }
                before = next;
            }
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn restart_replays_a_request_key_older_than_the_resident_history() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let request = w::SendRequest {
        companion_id: "ene".into(),
        text: "old request".into(),
        mutation: mutation("old-request-key", 0),
        ..Default::default()
    };
    let receipt = host
        .call({
            let request = request.clone();
            move |actor| {
                Box::pin(async move {
                    let receipt = actor.send(request).await?;
                    seed_journal(actor, "ene", 130).await?;
                    actor
                        .journal("ene")
                        .await?
                        .append(ene_core::mind::Record::Summary(ene_core::mind::Summary {
                            through: 130,
                            text: "summary".into(),
                        }))
                        .await?;
                    Ok(receipt)
                })
            }
        })
        .await?;
    host.shutdown.cancel();
    running.await?;

    let (host, running) = start(root.path()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            let journal = actor.journal("ene").await?;
            assert!(matches!(
                journal.messages(0..1).await?,
                std::borrow::Cow::Owned(_)
            ));
            assert_eq!(actor.send(request.clone()).await?.id, receipt.id);
            let error = actor
                .send(w::SendRequest {
                    text: "different request".into(),
                    ..request
                })
                .await
                .expect_err("the indexed key is already bound to the original request");
            assert_eq!(
                error.downcast_ref::<ApiError>().map(|error| error.0),
                Some(ErrorCode::Aborted)
            );
            assert_eq!(actor.journal("ene").await?.len(), 131);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn a_mind_conflict_discards_only_the_mind_update() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (summary, emotion, revision) = host
        .call(|actor| {
            Box::pin(async move {
                seed_journal(actor, "ene", 2).await?;
                let stored = crate::memory::put_mind(
                    actor,
                    w::MindChange {
                        mutation: mutation("reflection-mind", 0),
                        companion_id: "ene".into(),
                        mind: Some(w::Mind {
                            emotion: "calm".into(),
                            relationship: "trusted colleague".into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?;
                // The dialogue moved the mind on after reflection had started.
                crate::memory::commit_reflection(
                    actor,
                    "ene",
                    crate::memory::ReflectionProgress {
                        through: 2,
                        mind_revision: stored.revision - 1,
                        reflection: reflection(
                            "Talked about tea.",
                            vec![fact("利用者は紅茶が好き", 5, None)],
                            Some(ene_core::mind::MindPatch {
                                emotion: Some("sad".into()),
                                ..Default::default()
                            }),
                        ),
                        visible: Default::default(),
                        existing_revisions: Default::default(),
                        provenance: "conversation:1:2".into(),
                    },
                )
                .await?;
                let summary = actor
                    .journal("ene")
                    .await?
                    .summary
                    .as_ref()
                    .map(|summary| (summary.through, summary.text.clone()));
                let mind = crate::memory::mind(actor, "ene").await?;
                Ok((summary, mind.emotion, mind.revision))
            })
        })
        .await?;
    assert_eq!(
        search(&host, "紅茶").await?.items.len(),
        1,
        "the reflected fact still commits"
    );
    assert_eq!(summary, Some((2, "Talked about tea.".to_owned())));
    assert_eq!(emotion, "calm", "only the mind update is discarded");
    assert_eq!(revision, 1);
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

#[tokio::test]
async fn a_partial_mind_patch_keeps_the_fields_it_does_not_name() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (patched, unnamed) = host
        .call(|actor| {
            Box::pin(async move {
                seed_journal(actor, "ene", 2).await?;
                let stored = crate::memory::put_mind(
                    actor,
                    w::MindChange {
                        mutation: mutation("patch-mind", 0),
                        companion_id: "ene".into(),
                        mind: Some(w::Mind {
                            emotion: "calm".into(),
                            relationship: "trusted colleague".into(),
                            tendencies: vec!["careful".into()],
                            interests: vec!["tea".into()],
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?;
                crate::memory::commit_reflection(
                    actor,
                    "ene",
                    crate::memory::ReflectionProgress {
                        through: 1,
                        mind_revision: stored.revision,
                        reflection: reflection(
                            "A cheerful evening.",
                            Vec::new(),
                            Some(ene_core::mind::MindPatch {
                                emotion: Some("cheerful".into()),
                                ..Default::default()
                            }),
                        ),
                        visible: Default::default(),
                        existing_revisions: Default::default(),
                        provenance: "conversation:1:1".into(),
                    },
                )
                .await?;
                let patched = crate::memory::mind(actor, "ene").await?;
                // A reflection that names no field must not write a revision.
                crate::memory::commit_reflection(
                    actor,
                    "ene",
                    crate::memory::ReflectionProgress {
                        through: 2,
                        mind_revision: patched.revision,
                        reflection: reflection("Nothing changed.", Vec::new(), None),
                        visible: Default::default(),
                        existing_revisions: Default::default(),
                        provenance: "conversation:2:2".into(),
                    },
                )
                .await?;
                let unnamed = crate::memory::mind(actor, "ene").await?;
                Ok((patched, unnamed))
            })
        })
        .await?;
    assert_eq!(patched.revision, 2);
    assert_eq!(patched.emotion, "cheerful");
    assert_eq!(patched.relationship, "trusted colleague");
    assert_eq!(patched.tendencies, vec!["careful".to_owned()]);
    assert_eq!(patched.interests, vec!["tea".to_owned()]);
    assert_eq!(unnamed.revision, 2, "an empty patch writes nothing");
    assert_eq!(unnamed.emotion, "cheerful");
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

#[tokio::test]
async fn reflection_cannot_revive_a_forgotten_memory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            seed_journal(actor, "ene", 2).await?;
            let remembered = crate::memory::change_memory(
                actor,
                w::MemoryChange {
                    mutation: mutation("forgotten-remember", 0),
                    operation: w::memory_change::Operation::Remember.into(),
                    memory: Some(w::Memory {
                        companion_id: "ene".into(),
                        text: "利用者は紅茶が好き".into(),
                        importance: 5,
                        provenance: "user".into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                },
            )
            .await?;
            let remembered = applied_memory(remembered);
            let _forgotten = crate::memory::change_memory(
                actor,
                w::MemoryChange {
                    mutation: mutation("forgotten-forget", remembered.revision),
                    operation: w::memory_change::Operation::Forget.into(),
                    memory: Some(remembered.clone()).into(),
                    ..Default::default()
                },
            )
            .await?;
            crate::memory::commit_reflection(
                actor,
                "ene",
                crate::memory::ReflectionProgress {
                    through: 1,
                    mind_revision: 0,
                    reflection: reflection(
                        "Tea talk.",
                        vec![
                            // A paraphrase of the forgotten memory.
                            fact("利用者は紅茶が好きです", 6, None),
                            // Naming it as superseded must not revive it.
                            fact("全く違う事実", 4, Some(&remembered.id)),
                            // An unrelated fact still commits.
                            fact("新しい事実", 3, None),
                        ],
                        None,
                    ),
                    visible: Default::default(),
                    existing_revisions: [(remembered.id.clone(), remembered.revision)].into(),
                    provenance: "conversation:1:1".into(),
                },
            )
            .await
        })
    })
    .await?;
    assert_eq!(
        search(&host, "利用者は紅茶が好き")
            .await?
            .items
            .into_iter()
            .map(|memory| (memory.text, memory.importance))
            .collect::<Vec<_>>(),
        vec![("利用者は紅茶が好き".to_owned(), 0)],
        "a forgotten memory keeps its importance and gains no paraphrase"
    );
    assert_eq!(search(&host, "新しい事実").await?.items.len(), 1);
    assert_eq!(search(&host, "全く違う事実").await?.items.len(), 0);
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

#[tokio::test]
async fn reflection_supersedes_an_active_memory_it_corrects() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            seed_journal(actor, "ene", 2).await?;
            let remembered = crate::memory::change_memory(
                actor,
                w::MemoryChange {
                    mutation: mutation("correct-remember", 0),
                    operation: w::memory_change::Operation::Remember.into(),
                    memory: Some(w::Memory {
                        companion_id: "ene".into(),
                        text: "利用者は紅茶が好き".into(),
                        importance: 7,
                        provenance: "user".into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                },
            )
            .await?;
            let remembered = applied_memory(remembered);
            crate::memory::commit_reflection(
                actor,
                "ene",
                crate::memory::ReflectionProgress {
                    through: 1,
                    mind_revision: 0,
                    reflection: reflection(
                        "The user prefers green tea now.",
                        vec![fact("利用者は緑茶が好き", 6, Some(&remembered.id))],
                        None,
                    ),
                    visible: Default::default(),
                    existing_revisions: [(remembered.id.clone(), remembered.revision)].into(),
                    provenance: "conversation:1:1".into(),
                },
            )
            .await
        })
    })
    .await?;
    let new = search(&host, "緑茶")
        .await?
        .items
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no new memory"))?;
    let old = search(&host, "紅茶")
        .await?
        .items
        .into_iter()
        .find(|memory| memory.text == "利用者は紅茶が好き")
        .ok_or_else(|| anyhow::anyhow!("superseded memory missing"))?;
    assert_eq!(old.importance, 2, "a corrected memory is capped at 2");
    assert_eq!(old.superseded_by, new.id);
    assert_eq!(old.revision, 2);
    assert_eq!(new.text, "利用者は緑茶が好き");
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

#[tokio::test]
async fn a_direct_correction_wins_against_in_flight_reflection() -> Result<()> {
    use w::memory_change::Operation;

    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            seed_journal(actor, "ene", 2).await?;
            let original = applied_memory(
                crate::memory::change_memory(
                    actor,
                    w::MemoryChange {
                        mutation: mutation("original-color", 0),
                        operation: Operation::Remember.into(),
                        memory: Some(w::Memory {
                            companion_id: "ene".into(),
                            text: "The favorite color is red.".into(),
                            importance: 5,
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?,
            );
            let corrected = applied_memory(
                crate::memory::change_memory(
                    actor,
                    w::MemoryChange {
                        mutation: mutation("correct-color", original.revision),
                        operation: Operation::Correct.into(),
                        memory: Some(w::Memory {
                            text: "The favorite color is blue.".into(),
                            ..original.clone()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?,
            );
            crate::memory::commit_reflection(
                actor,
                "ene",
                crate::memory::ReflectionProgress {
                    through: 1,
                    mind_revision: 0,
                    reflection: reflection(
                        "Color discussion.",
                        vec![fact("The favorite color is orange.", 5, Some(&original.id))],
                        None,
                    ),
                    visible: Default::default(),
                    existing_revisions: [(original.id.clone(), original.revision)].into(),
                    provenance: "conversation:1:1".into(),
                },
            )
            .await?;
            let mut db = actor.db.acquire().await?;
            let replacement: String =
                sqlx::query_scalar("SELECT superseded_by FROM memories WHERE id=?")
                    .bind(&original.id)
                    .fetch_one(&mut *db)
                    .await?;
            assert_eq!(replacement, corrected.id);
            Ok(())
        })
    })
    .await?;
    assert_eq!(search(&host, "orange").await?.items, []);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

mod mcp_tests;
mod regression_tests;
mod screen_tests;
mod voice_tests;
