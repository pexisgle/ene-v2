use crate::{
    actor::{Actor, Host, id, now},
    approval::Operation,
    error::ApiError,
};
use anyhow::{Context as _, Result};
use connectrpc::ErrorCode;
use ene_core::policy::PermissionIntent;
use ene_rpc::{self as w, event::Payload, model_selection::Role};

async fn start(path: &std::path::Path) -> Result<(Host, tokio::task::JoinHandle<()>)> {
    Actor::start(path.to_owned()).await
}

/// Starts a host in a fresh state directory.
async fn boot() -> Result<(tempfile::TempDir, Host, tokio::task::JoinHandle<()>)> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    Ok((root, host, running))
}

/// Serves `router` on a loopback port; answers the server task and its base URL.
async fn serve(
    router: axum::Router,
) -> Result<(tokio::task::JoinHandle<std::io::Result<()>>, String)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    Ok((
        tokio::spawn(async move { axum::serve(listener, router).await }),
        base,
    ))
}

async fn stop(host: &Host, running: tokio::task::JoinHandle<()>) -> Result<()> {
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// Gives a companion `voice` on every speech model it has chosen.
fn speak_as(companion: &mut w::Companion, voice: &str) {
    companion.voices = companion
        .models
        .iter()
        .filter(|model| model.role == Role::Synthesis)
        .map(|model| w::Voice {
            model: model.model.clone(),
            voice: voice.into(),
            ..Default::default()
        })
        .collect();
}

fn remember(text: &str, importance: u32) -> w::MemoryChange {
    w::MemoryChange {
        operation: w::memory_change::Operation::Remember.into(),
        memory: Some(w::Memory {
            companion_id: "ene".into(),
            text: text.into(),
            importance,
            ..Default::default()
        })
        .into(),
        ..Default::default()
    }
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
    stop(&host, running).await?;

    let (host, running) = start(root.path()).await?;
    let value = tokio::task::spawn_blocking({
        let account = account.clone();
        move || crate::keyring::entry(&account)?.get_password()
    })
    .await??;
    host.call(move |actor| Box::pin(actor.models.write_credential(account, None)))
        .await?;
    stop(&host, running).await?;
    assert_eq!(value, "fixture-secret");
    Ok(())
}

#[tokio::test]
async fn forgotten_memory_stays_searchable_and_erasure_removes_it() -> Result<()> {
    let (_root, host, running) = boot().await?;
    let memory = host
        .call(|actor| {
            Box::pin(crate::memory::change_memory(
                actor,
                remember("Hiking in alpine forests", 10),
            ))
        })
        .await?;
    let memory = applied_memory(memory);
    let forgotten = host
        .call(move |actor| {
            Box::pin(crate::memory::change_memory(
                actor,
                w::MemoryChange {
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
                operation: w::memory_change::Operation::Erase.into(),
                memory: Some(forgotten).into(),
                ..Default::default()
            },
        ))
    })
    .await?;
    let explicit = search(&host, "alpine").await?;
    assert_eq!(explicit.items, [] as [ene_rpc::Memory; 0]);
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn always_allow_answers_the_card_and_saves_an_allow_rule() -> Result<()> {
    let (_root, host, running) = boot().await?;
    let mut events = host
        .call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
        .await?;
    let action = PermissionIntent::new(
        "fixture",
        "write_note",
        serde_json::from_value(serde_json::json!({"text":"a note"}))?,
    )?;
    let operation = Operation {
        companion: "ene".into(),
        run: String::new(),
        brief: "write a note".into(),
        cancel: host.shutdown.child_token(),
    };
    let confirmation = tokio::spawn({
        let host = host.clone();
        let operation = operation.clone();
        let action = action.clone();
        async move { host.authorize(&operation, action).await }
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
    assert_eq!(card.operation, "write_note");
    let answer = w::ApprovalAnswer {
        id: card.id,
        choice: w::approval_answer::Choice::AlwaysAllow.into(),
        ..Default::default()
    };
    host.call({
        let answer = answer.clone();
        move |actor| Box::pin(crate::approval::answer(actor, answer))
    })
    .await?;
    confirmation.await??;
    let again = host
        .call(move |actor| Box::pin(crate::approval::answer(actor, answer)))
        .await
        .expect_err("a card is answered once");
    assert_eq!(
        again.downcast_ref::<ApiError>().map(|error| error.0),
        Some(ErrorCode::NotFound)
    );
    // The saved rule lets the next identical operation through without a card.
    host.authorize(&operation, action).await?;
    let rules = host
        .call(|actor| Box::pin(async { Ok(actor.settings().await?.rules) }))
        .await?;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].effect, w::RuleEffect::Allow);
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn a_recreated_rule_takes_a_new_revision_and_a_stale_write_is_refused() -> Result<()> {
    let (_root, host, running) = boot().await?;
    host.call(|actor| {
        Box::pin(async {
            let change = |mode: w::RuleEffect| w::Rule {
                operation: "work.read".into(),
                effect: mode.into(),
                ..Default::default()
            };
            let old = actor.put_rule(change(w::RuleEffect::Allow)).await?;
            let delete = w::Id {
                id: old.id.clone(),
                ..Default::default()
            };
            actor.delete_record("rule", delete.clone()).await?;
            actor.delete_record("rule", delete).await?;
            let replacement = actor.put_rule(change(w::RuleEffect::Deny)).await?;
            assert_eq!(old.id, replacement.id);
            assert_ne!(old.revision, replacement.revision);
            let stale = actor.put_rule(change(w::RuleEffect::Allow)).await;
            assert!(
                stale.is_err(),
                "a write based on an older revision is refused"
            );
            assert_eq!(
                actor.settings().await?.rules,
                std::slice::from_ref(&replacement)
            );
            let last = actor
                .put_rule(w::Rule {
                    revision: replacement.revision,
                    ..change(w::RuleEffect::Allow)
                })
                .await?;
            assert_eq!(actor.settings().await?.rules, [last]);
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn a_device_dispatch_runs_only_the_approved_call() -> Result<()> {
    let (_root, host, running) = boot().await?;
    let (approved, changed) = host
        .call(|actor| {
            Box::pin(async {
                seed_dialogue_activation(actor).await?;
                let approved =
                    crate::device::prepare_device(actor, "ene", "body.motion", Default::default())?;
                let mut arguments = serde_json::Map::new();
                arguments.insert("window".into(), serde_json::json!("other"));
                let changed = crate::device::prepare_device(actor, "ene", "body.motion", arguments);
                Ok((approved, changed.ok()))
            })
        })
        .await?;
    let operation = Operation {
        companion: "ene".into(),
        run: String::new(),
        brief: "watch the active window".into(),
        cancel: host.shutdown.child_token(),
    };
    // The approval is verified before `dispatch` is reached; what the device
    // sees is decided by its own check of the capability it still offers.
    let _authorization = host.authorize(&operation, approved.clone()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            if let Some(changed) = changed {
                assert!(
                    crate::device::dispatch(actor, &operation, &changed)
                        .await
                        .is_err()
                );
            }
            operation.cancel.cancel();
            assert!(
                crate::device::dispatch(actor, &operation, &approved)
                    .await
                    .is_err()
            );
            assert!(actor.device_ops.is_empty());
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn cancelling_dialogue_removes_its_pending_approval_and_publishes_the_snapshot() -> Result<()>
{
    let (_root, host, running) = boot().await?;
    host.call(|actor| Box::pin(async {
        let generation = seed_dialogue_activation(actor).await?;
        let cancel = actor.host.shutdown.child_token();
        actor.conversations.turns.insert("ene".into(), crate::actor::Turn {
            id: "dialogue".into(),
            cancel: cancel.clone(),
            partial_text: String::new(),
        });
        let action = PermissionIntent::new("fixture-desktop", "body.motion", Default::default())?
            .on_device("fixture-desktop", generation);
        let mut pending = crate::approval::ask(actor, &Operation {
            companion: "ene".into(),
            run: "dialogue".into(),
            brief: "play a gesture".into(),
            cancel: cancel.clone(),
        }, action).await?;
        assert_eq!(actor.snapshot().await?.approvals.len(), 1);
        let mut events = actor.events.subscribe();
        actor.cancel_turn("ene").await;
        assert!(cancel.is_cancelled());
        assert!(actor.approvals.pending.is_empty());
        assert!(matches!(
            pending.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(event.payload, Some(Payload::Snapshot(snapshot)) if snapshot.approvals.is_empty())
        }));
        Ok(())
    })).await?;
    stop(&host, running).await?;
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
        .put_connection(w::Connection {
            name: "fixture".into(),
            endpoint,
            enabled: true,
            kind: w::ProviderKind::Model.into(),
            adapter: "openai-compatible".into(),
            ..Default::default()
        })
        .await?;
    let mut companion = actor.companion("ene").await?;
    companion.models.extend(roles.iter().map(|&role| {
        w::ModelSelection {
            role: role.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
            params_json: w::ModelParams {
                image_input,
                ..Default::default()
            }
            .to_json(),
            ..Default::default()
        }
    }));
    actor.put_companion(companion).await
}

/// Points the companion's dialogue model at the streaming fixture and pins one
/// memory that must reach the prompt but never the journal.
async fn seed_streamed_dialogue(actor: &mut Actor, base: String) -> Result<()> {
    seed_models(actor, format!("{base}/v1"), &[Role::Dialogue], None).await?;
    crate::memory::change_memory(actor, remember("pinned memory for this prompt only", 10)).await?;
    Ok(())
}

/// Registers the desktop fixture, activates the companion on it, and publishes the
/// first perception. Returns the generation that perception carried.
async fn seed_dialogue_activation(actor: &mut Actor) -> Result<u64> {
    crate::device::connect(
        actor,
        "fixture-desktop",
        vec![
            // What it perceives by itself, which is what a report needs.
            w::Capability {
                name: "eye.sense".into(),
                schema_json: r#"{"type":"object"}"#.into(),
                sense: true,
                ..Default::default()
            },
            w::Capability {
                name: "body.motion".into(),
                schema_json: r#"{"type":"object","additionalProperties":false}"#.into(),
                read_only: true,
                dialogue: true,
                ..Default::default()
            },
        ],
    )
    .await?;
    let active = crate::device::activate(
        actor,
        w::ActivationRequest {
            companion_id: "ene".into(),
            device_id: "fixture-desktop".into(),
            ..Default::default()
        },
    )
    .await?;
    crate::device::perception::perception(
        actor,
        "fixture-desktop",
        w::Perception {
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
                        .get("fixture-desktop")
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
    let (fixture, base) = serve(router).await?;
    let (_root, host, running) = boot().await?;
    let mut events = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, base).await?;
                Ok(actor.events.subscribe())
            })
        })
        .await?;
    host.call(|actor| Box::pin(async move { seed_dialogue_activation(actor).await }))
        .await?;
    wait_for_observation(&host).await?;
    host.call(|actor| {
        Box::pin(actor.send(w::SendRequest {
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
                "fixture-desktop",
                w::Perception::default(),
            )
            .await?;
            assert!(
                actor
                    .observations
                    .get("fixture-desktop")
                    .is_none_or(|current| current.value.is_none())
            );
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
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

fn progress(
    through: u64,
    mind_revision: i64,
    provenance: &str,
    reflection: ene_core::mind::Reflection,
) -> crate::memory::ReflectionProgress {
    crate::memory::ReflectionProgress {
        through,
        mind_revision,
        reflection,
        visible: Default::default(),
        existing_revisions: Default::default(),
        provenance: provenance.into(),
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

/// Answers embeddings with 503, first holding the request for `input` until
/// `release` is notified.
fn blocking_embeddings(
    input: &'static str,
    started: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
) -> axum::routing::MethodRouter {
    axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
        let (started, release) = (started.clone(), release.clone());
        async move {
            if request["input"] == input || request["input"][0] == input {
                started.notify_one();
                release.notified().await;
            }
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        }
    })
}

/// Gives the companion an embedding role on its dialogue connection.
async fn seed_embedding_role(actor: &mut Actor) -> Result<()> {
    let mut companion = actor.companion("ene").await?;
    companion.models.push(w::ModelSelection {
        role: Role::Embedding.into(),
        ..companion.models[0].clone()
    });
    actor.put_companion(companion).await?;
    Ok(())
}

#[tokio::test]
async fn dialogue_rechecks_lexical_memories_after_an_embedding_failure() -> Result<()> {
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    let body = Arc::new(Mutex::new(serde_json::Value::Null));
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let router = streamed_reply_router(body.clone()).route(
        "/v1/embeddings",
        blocking_embeddings("Hello", started.clone(), release.clone()),
    );
    let (fixture, base) = serve(router).await?;
    let (_root, host, running) = boot().await?;
    let mut events = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, base).await?;
                seed_embedding_role(actor).await?;
                let events = actor.events.subscribe();
                actor
                    .send(w::SendRequest {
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
    stop(&host, running).await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn emergency_stop_completes_while_memory_search_waits_for_the_provider() -> Result<()> {
    use axum::{Router, http::StatusCode, routing::post};
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Notify;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Router::new()
        .route(
            "/v1/embeddings",
            blocking_embeddings("pinned memory", started.clone(), release.clone()),
        )
        .route(
            "/v1/chat/completions",
            post(std::future::pending::<StatusCode>),
        );
    let (provider, base) = serve(provider).await?;
    let (_root, host, running) = boot().await?;
    let receipt = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, base).await?;
                seed_embedding_role(actor).await?;
                actor
                    .submit_work(
                        w::WorkInput {
                            companion_id: "ene".into(),
                            instruction: "summarize the notes".into(),
                            ..Default::default()
                        },
                        None,
                    )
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
                let active = &actor.work[&receipt.session_id].session;
                assert_eq!(active.runs[0].outcome, w::Outcome::Running);
                actor.stop_session(&receipt.session_id, None).await?;
                assert!(actor.work.is_empty());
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
    stop(&host, running).await?;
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
                client_id: None,
            })
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn history_pages_cross_the_resident_boundary_without_skipping_positions() -> Result<()> {
    let (_root, host, running) = boot().await?;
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
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn a_resent_message_older_than_the_resident_history_is_taken_once() -> Result<()> {
    let (root, host, running) = boot().await?;
    let request = w::SendRequest {
        companion_id: "ene".into(),
        text: "old request".into(),
        message_id: "draft-1".into(),
        ..Default::default()
    };
    // The message the client already sent, back when a companion answered it.
    // It is journalled here directly: this host has no dialogue model, so a send
    // would fail and take its own message back.
    let turn = host
        .call({
            let text = request.text.clone();
            move |actor| {
                Box::pin(async move {
                    let turn = id();
                    actor
                        .append_message(
                            "ene",
                            ene_core::mind::Message {
                                id: turn.clone(),
                                turn_id: turn.clone(),
                                role: ene_core::mind::Role::User,
                                text,
                                time: now(),
                            },
                            Some("draft-1".into()),
                        )
                        .await?;
                    seed_journal(actor, "ene", 130).await?;
                    actor
                        .journal("ene")
                        .await?
                        .append(ene_core::mind::Record::Summary(ene_core::mind::Summary {
                            through: 130,
                            text: "summary".into(),
                        }))
                        .await?;
                    Ok::<_, anyhow::Error>(turn)
                })
            }
        })
        .await?;
    stop(&host, running).await?;

    let (host, running) = start(root.path()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            assert_eq!(actor.send(request.clone()).await?.id, turn);
            assert_eq!(actor.journal("ene").await?.len(), 131);
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn a_mind_conflict_discards_only_the_mind_update() -> Result<()> {
    let (_root, host, actor) = boot().await?;
    let (summary, emotion, revision) = host
        .call(|actor| {
            Box::pin(async move {
                seed_journal(actor, "ene", 2).await?;
                let stored = crate::memory::put_mind(
                    actor,
                    w::MindChange {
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
                    progress(
                        2,
                        stored.revision - 1,
                        "conversation:1:2",
                        reflection(
                            "Talked about tea.",
                            vec![fact("利用者は紅茶が好き", 5, None)],
                            Some(ene_core::mind::MindPatch {
                                emotion: Some("sad".into()),
                                ..Default::default()
                            }),
                        ),
                    ),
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
    stop(&host, actor).await?;
    Ok(())
}

#[tokio::test]
async fn a_partial_mind_patch_keeps_the_fields_it_does_not_name() -> Result<()> {
    let (_root, host, actor) = boot().await?;
    let (patched, unnamed) = host
        .call(|actor| {
            Box::pin(async move {
                seed_journal(actor, "ene", 2).await?;
                let stored = crate::memory::put_mind(
                    actor,
                    w::MindChange {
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
                    progress(
                        1,
                        stored.revision,
                        "conversation:1:1",
                        reflection(
                            "A cheerful evening.",
                            Vec::new(),
                            Some(ene_core::mind::MindPatch {
                                emotion: Some("cheerful".into()),
                                ..Default::default()
                            }),
                        ),
                    ),
                )
                .await?;
                let patched = crate::memory::mind(actor, "ene").await?;
                // A reflection that names no field must not write a revision.
                crate::memory::commit_reflection(
                    actor,
                    "ene",
                    progress(
                        2,
                        patched.revision,
                        "conversation:2:2",
                        reflection("Nothing changed.", Vec::new(), None),
                    ),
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
    stop(&host, actor).await?;
    Ok(())
}

#[tokio::test]
async fn reflection_cannot_revive_a_forgotten_memory() -> Result<()> {
    let (_root, host, actor) = boot().await?;
    host.call(|actor| {
        Box::pin(async move {
            seed_journal(actor, "ene", 2).await?;
            let remembered = crate::memory::change_memory(
                actor,
                w::MemoryChange {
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
                    existing_revisions: [(remembered.id.clone(), remembered.revision)].into(),
                    ..progress(
                        1,
                        0,
                        "conversation:1:1",
                        reflection(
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
                    )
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
    stop(&host, actor).await?;
    Ok(())
}

#[tokio::test]
async fn reflection_supersedes_an_active_memory_it_corrects() -> Result<()> {
    let (_root, host, actor) = boot().await?;
    host.call(|actor| {
        Box::pin(async move {
            seed_journal(actor, "ene", 2).await?;
            let remembered = crate::memory::change_memory(
                actor,
                w::MemoryChange {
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
                    existing_revisions: [(remembered.id.clone(), remembered.revision)].into(),
                    ..progress(
                        1,
                        0,
                        "conversation:1:1",
                        reflection(
                            "The user prefers green tea now.",
                            vec![fact("利用者は緑茶が好き", 6, Some(&remembered.id))],
                            None,
                        ),
                    )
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
    stop(&host, actor).await?;
    Ok(())
}

#[tokio::test]
async fn a_direct_correction_wins_against_in_flight_reflection() -> Result<()> {
    use w::memory_change::Operation;

    let (_root, host, running) = boot().await?;
    host.call(|actor| {
        Box::pin(async move {
            seed_journal(actor, "ene", 2).await?;
            let original = applied_memory(
                crate::memory::change_memory(actor, remember("The favorite color is red.", 5))
                    .await?,
            );
            let corrected = applied_memory(
                crate::memory::change_memory(
                    actor,
                    w::MemoryChange {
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
                    existing_revisions: [(original.id.clone(), original.revision)].into(),
                    ..progress(
                        1,
                        0,
                        "conversation:1:1",
                        reflection(
                            "Color discussion.",
                            vec![fact("The favorite color is orange.", 5, Some(&original.id))],
                            None,
                        ),
                    )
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
    stop(&host, running).await?;
    Ok(())
}

/// The names of the tools one captured chat request offers.
fn tool_names(request: &serde_json::Value) -> Vec<String> {
    request["tools"].as_array().map_or_default(|tools| {
        tools
            .iter()
            .filter_map(|tool| {
                tool.get("function")
                    .and_then(|function| function["name"].as_str())
                    .or_else(|| tool["name"].as_str())
                    .map(str::to_owned)
            })
            .collect()
    })
}

/// Points the companion's dialogue selection at one reasoning effort.
async fn choose_dialogue_effort(actor: &mut Actor, effort: w::ReasoningEffort) -> Result<()> {
    let mut companion = actor.companion("ene").await?;
    for model in &mut companion.models {
        if model.role.as_known() == Some(Role::Dialogue) {
            let mut params = w::ModelParams::of(model);
            params.set_effort(effort);
            model.params_json = params.to_json();
        }
    }
    actor.put_companion(companion).await?;
    Ok(())
}

/// The dialogue request asks for the effort its selection names, and for none
/// when the selection leaves the model's default standing.
#[tokio::test]
async fn the_dialogue_request_carries_its_reasoning_effort() -> Result<()> {
    use std::sync::{Arc, Mutex};

    let body = Arc::new(Mutex::new(serde_json::Value::Null));
    let (fixture, base) = serve(streamed_reply_router(body.clone())).await?;
    let (_root, host, running) = boot().await?;
    let mut events = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, base).await?;
                Ok(actor.events.subscribe())
            })
        })
        .await?;
    let say = |text: &'static str| {
        let host = host.clone();
        async move {
            host.call(move |actor| {
                Box::pin(actor.send(w::SendRequest {
                    companion_id: "ene".into(),
                    text: text.into(),
                    ..Default::default()
                }))
            })
            .await?;
            Ok::<_, anyhow::Error>(())
        }
    };
    say("Hello").await?;
    collect_streamed_reply(&mut events).await?;
    let asked = body.lock().expect("captured request").clone();
    assert!(
        asked.get("reasoning_effort").is_none(),
        "an unset effort must send none: {asked}"
    );
    // A chosen effort reaches the provider, and the cache key names the
    // conversation it belongs to.
    host.call(|actor| {
        Box::pin(async move { choose_dialogue_effort(actor, w::ReasoningEffort::High).await })
    })
    .await?;
    say("Hello again").await?;
    collect_streamed_reply(&mut events).await?;
    let asked = body.lock().expect("captured request").clone();
    assert_eq!(asked["reasoning_effort"], "high", "{asked}");
    assert_eq!(asked["prompt_cache_key"], "ene:dialogue", "{asked}");
    stop(&host, running).await?;
    fixture.abort();
    Ok(())
}

/// The committed turn offers the dialogue's own tools as well as the device
/// capabilities it may call.
#[tokio::test]
async fn the_committed_turn_offers_the_dialogue_tools() -> Result<()> {
    use std::sync::{Arc, Mutex};

    let body = Arc::new(Mutex::new(serde_json::Value::Null));
    let (fixture, base) = serve(streamed_reply_router(body.clone())).await?;
    let (_root, host, running) = boot().await?;
    let mut events = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, base).await?;
                Ok(actor.events.subscribe())
            })
        })
        .await?;
    host.call(|actor| {
        Box::pin(actor.send(w::SendRequest {
            companion_id: "ene".into(),
            text: "Hello".into(),
            ..Default::default()
        }))
    })
    .await?;
    collect_streamed_reply(&mut events).await?;
    let asked = body.lock().expect("captured request").clone();
    let names = tool_names(&asked);
    for expected in ["work", "schedule", "memory", "skill"] {
        assert!(
            names.iter().any(|name| name == expected),
            "the dialogue request must offer `{expected}`: {names:?}"
        );
    }
    stop(&host, running).await?;
    fixture.abort();
    Ok(())
}

/// An effort the model does not offer is refused where it is saved.
#[tokio::test]
async fn a_reasoning_effort_the_model_does_not_offer_is_refused() -> Result<()> {
    let (_root, host, running) = boot().await?;
    host.call(|actor| {
        Box::pin(async move {
            seed_models(
                actor,
                "http://127.0.0.1:9/v1".into(),
                &[Role::Dialogue],
                None,
            )
            .await?;
            // An OpenAI-compatible provider offers the portable middle only.
            choose_dialogue_effort(actor, w::ReasoningEffort::High).await
        })
    })
    .await?;
    let refused = host
        .call(|actor| {
            Box::pin(async move { choose_dialogue_effort(actor, w::ReasoningEffort::Max).await })
        })
        .await
        .expect_err("an effort the provider does not offer is refused");
    assert_eq!(
        refused.downcast_ref::<ApiError>().map(|error| error.0),
        Some(ErrorCode::InvalidArgument),
        "{refused}"
    );
    stop(&host, running).await?;
    Ok(())
}

/// The Authorization header one captured chat request carried.
fn authorized_reply_router(seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> axum::Router {
    use axum::{Router, routing::post};

    Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: axum::http::HeaderMap| {
                let seen = seen.clone();
                async move {
                    let authorization = headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    seen.lock().expect("recorded authorization").push(authorization);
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

/// A connection whose key is written again authenticates its next request with
/// the new key: the resolved credential is never reused across the change.
#[tokio::test]
async fn a_rewritten_credential_authenticates_the_next_request() -> Result<()> {
    use std::sync::{Arc, Mutex};

    // The in-memory credential store keeps the test off the owner's keychain.
    crate::keyring::use_session_store();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (fixture, base) = serve(authorized_reply_router(seen.clone())).await?;
    let (_root, host, running) = boot().await?;
    let (mut events, connection_id) = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, base).await?;
                let companion = actor.companion("ene").await?;
                let connection_id = companion.models[0].connection_id.clone();
                Ok::<_, anyhow::Error>((actor.events.subscribe(), connection_id))
            })
        })
        .await?;
    let key = |secret: &'static str| {
        let host = host.clone();
        let connection_id = connection_id.clone();
        async move {
            let connection = host
                .call(move |actor| Box::pin(async move { actor.connection(&connection_id).await }))
                .await?;
            crate::configuration::credential::put(
                host,
                w::ConnectionChange {
                    connection: connection.into(),
                    secret: Some(secret.into()),
                    ..Default::default()
                },
            )
            .await
        }
    };
    let say = |text: &'static str| {
        let host = host.clone();
        async move {
            host.call(move |actor| {
                Box::pin(actor.send(w::SendRequest {
                    companion_id: "ene".into(),
                    text: text.into(),
                    ..Default::default()
                }))
            })
            .await?;
            Ok::<_, anyhow::Error>(())
        }
    };
    key("first-key").await?;
    say("Hello").await?;
    collect_streamed_reply(&mut events).await?;
    key("second-key").await?;
    say("Hello again").await?;
    collect_streamed_reply(&mut events).await?;
    let seen = seen.lock().expect("recorded authorization").clone();
    assert_eq!(
        seen,
        vec![
            "Bearer first-key".to_owned(),
            "Bearer second-key".to_owned()
        ]
    );
    stop(&host, running).await?;
    fixture.abort();
    Ok(())
}

/// A speech engine that is slow to warm delays the voice, not the reply.
#[tokio::test]
async fn a_slow_speech_engine_does_not_delay_the_dialogue_request() -> Result<()> {
    use axum::{Router, routing::post};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::sync::Notify;

    let warming = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let answered = Arc::new(parking_lot::Mutex::new(None::<Instant>));
    let router = Router::new()
        // The style the speech warm-up loads before the first clause.
        .route(
            "/initialize_speaker",
            post({
                let (warming, release) = (warming.clone(), release.clone());
                move || {
                    let (warming, release) = (warming.clone(), release.clone());
                    async move {
                        warming.notify_one();
                        release.notified().await;
                        "true"
                    }
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post({
                let answered = answered.clone();
                move || {
                    let answered = answered.clone();
                    async move {
                        *answered.lock() = Some(Instant::now());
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
                }
            }),
        );
    let (fixture, base) = serve(router).await?;
    let (_root, host, running) = boot().await?;
    let mut events = host
        .call({
            let base = base.clone();
            move |actor| {
                Box::pin(async move {
                    seed_models(actor, format!("{base}/v1"), &[Role::Dialogue], None).await?;
                    let speech = actor
                        .put_connection(w::Connection {
                            name: "slow speech".into(),
                            adapter: "voicevox".into(),
                            endpoint: base,
                            enabled: true,
                            kind: w::ProviderKind::Model.into(),
                            ..Default::default()
                        })
                        .await?;
                    let mut companion = actor.companion("ene").await?;
                    companion.models.push(w::ModelSelection {
                        role: Role::Synthesis.into(),
                        connection_id: speech.id,
                        model: "3".into(),
                        ..Default::default()
                    });
                    actor.put_companion(companion).await?;
                    Ok(actor.events.subscribe())
                })
            }
        })
        .await?;
    host.call(|actor| {
        Box::pin(actor.send(w::SendRequest {
            companion_id: "ene".into(),
            text: "Hello".into(),
            ..Default::default()
        }))
    })
    .await?;
    // The engine warm-up is stuck until this test lets it answer: the reply
    // reaches the provider while the engine is still loading the style,
    // rather than behind the warm-up's own timeout.
    tokio::time::timeout(Duration::from_secs(4), warming.notified()).await?;
    let asked = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(at) = *answered.lock() {
                return Ok::<_, anyhow::Error>(at);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("the reply waited for the speech warm-up")??;
    assert!(asked < Instant::now());
    release.notify_one();
    let (reply, _) = collect_streamed_reply(&mut events).await?;
    assert_eq!(reply, "The streamed companion reply");
    stop(&host, running).await?;
    fixture.abort();
    Ok(())
}

mod action_history_tests;
mod failed_message_tests;
mod mcp_tests;
mod picture_tests;
mod quick_reply_tests;
mod real_speech_bench;
mod regression_tests;
mod tool_call_text_tests;
mod voice_tests;

#[tokio::test]
async fn deleting_a_companion_removes_only_what_it_owned() -> Result<()> {
    let (_root, host, running) = boot().await?;
    let counts = host
        .call(|actor| {
            Box::pin(async move {
                actor
                    .put_companion(w::Companion {
                        id: "mika".into(),
                        name: "Mika".into(),
                        ..Default::default()
                    })
                    .await?;
                for companion in ["ene", "mika"] {
                    for statement in [
                        "INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,message_id) VALUES(?1,0,'m','t','user','hello',0,?1 || '-m')",
                        "INSERT INTO memories(id,companion_id,shared,revision,text,importance,provenance,updated_at,last_used) VALUES(?1 || '-own',?1,0,1,'own',5,'{}',0,0),(?1 || '-shared',?1,1,1,'shared',5,'{}',0,0)",
                        "INSERT INTO skills VALUES(?1,'skill','overview','steps')",
                        "INSERT INTO records VALUES('mind',?1,1,'{}')",
                        "INSERT INTO records VALUES('work',?1 || '-work',1,json_object('companionId',?1))",
                    ] {
                        sqlx::query(statement).bind(companion).execute(&actor.db).await?;
                    }
                }
                actor.conversations.reflecting.insert("mika".into(), 1);
                actor
                    .delete_record("companion", w::Id { id: "mika".into(), ..Default::default() })
                    .await?;
                assert!(!actor.conversations.reflecting.contains_key("mika"));
                let mut counts = Vec::new();
                for statement in [
                    "SELECT count(*) FROM conversation_messages",
                    "SELECT count(*) FROM memories WHERE shared=0",
                    "SELECT count(*) FROM memories WHERE shared=1",
                    "SELECT count(*) FROM skills",
                    "SELECT count(*) FROM records WHERE kind IN ('mind','work')",
                ] {
                    let (count,): (i64,) = sqlx::query_as(statement).fetch_one(&actor.db).await?;
                    counts.push(count);
                }
                Ok(counts)
            })
        })
        .await?;
    // Ene keeps all of its rows; Mika's own rows go and its shared fact stays.
    assert_eq!(counts, [1, 1, 2, 1, 2]);
    stop(&host, running).await?;
    Ok(())
}
