use crate::approval::ApprovalCommands as _;
use crate::configuration::ConfigurationCommands as _;
use crate::device::{DeviceCommands as _, perception::PerceptionCommands as _};
use crate::memory::MemoryCommands as _;
use crate::work::WorkCommands as _;

use crate::{
    actor::{Actor, Host},
    approval::Operation,
    error::ApiError,
};
use anyhow::Result;
use connectrpc::ErrorCode;
use ene_core::policy::{Action, Effect, Target};
use ene_rpc::{self as w, event::Payload};

async fn start(path: &std::path::Path) -> Result<(Host, tokio::task::JoinHandle<()>)> {
    std::fs::create_dir_all(path.join("conversations"))?;
    Actor::start(path.to_owned()).await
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
            Box::pin(
                actor.change_memory(w::MemoryChange {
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
                }),
            )
        })
        .await?;
    let forgotten = host
        .call(move |actor| {
            Box::pin(actor.change_memory(w::MemoryChange {
                mutation: mutation("forget", memory.revision),
                operation: w::memory_change::Operation::Forget.into(),
                memory: Some(memory).into(),
                ..Default::default()
            }))
        })
        .await?;
    let (implicit, explicit) = host
        .call(|actor| {
            Box::pin(async {
                Ok((
                    actor.recall("ene", "alpine").await?,
                    actor
                        .search_memories(w::MemoryQuery {
                            companion_id: "ene".into(),
                            query: "alpine".into(),
                            limit: 10,
                            ..Default::default()
                        })
                        .await?,
                ))
            })
        })
        .await?;
    assert_eq!(implicit, [] as [ene_rpc::Memory; 0]);
    assert_eq!(explicit.items.len(), 1);
    host.call(move |actor| {
        Box::pin(actor.change_memory(w::MemoryChange {
            mutation: mutation("erase", forgotten.revision),
            operation: w::memory_change::Operation::Erase.into(),
            memory: Some(forgotten).into(),
            ..Default::default()
        }))
    })
    .await?;
    let explicit = host
        .call(|actor| {
            Box::pin(actor.search_memories(w::MemoryQuery {
                companion_id: "ene".into(),
                query: "alpine".into(),
                limit: 10,
                ..Default::default()
            }))
        })
        .await?;
    assert_eq!(explicit.items, [] as [ene_rpc::Memory; 0]);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn approval_cannot_be_consumed_with_a_different_digest() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let mut events = host
        .call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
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
                Box::pin(actor.answer(w::ApprovalAnswer {
                    digest: "modified".into(),
                    ..request
                }))
            }
        })
        .await
        .expect_err("the changed digest must not consume the card");
    assert_eq!(
        error.downcast_ref::<ApiError>().map(|error| error.0),
        Some(ErrorCode::Aborted)
    );
    assert!(!confirmation.is_finished());
    host.call(move |actor| Box::pin(actor.answer(request)))
        .await?;
    assert_eq!(confirmation.await??, digest);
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

/// Points the companion's dialogue model at the streaming fixture and pins one
/// memory that must reach the prompt but never the journal.
async fn seed_streamed_dialogue(actor: &mut Actor, endpoint: String) -> Result<()> {
    let connection = actor
        .put_connection(w::ConnectionChange {
            mutation: mutation("provider", 0),
            connection: Some(w::Connection {
                name: "fixture".into(),
                endpoint,
                enabled: true,
                kind: w::ProviderKind::OpenaiCompatible.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    let mut companion = actor.companion("ene").await?;
    companion.models.push(w::ModelSelection {
        role: w::model_selection::Role::Dialogue.into(),
        connection_id: connection.id,
        model: "fixture".into(),
        ..Default::default()
    });
    actor
        .put_companion(w::CompanionChange {
            mutation: mutation("companion", companion.revision),
            companion: Some(companion).into(),
            ..Default::default()
        })
        .await?;
    actor
        .change_memory(w::MemoryChange {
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
        })
        .await?;
    Ok(())
}

/// Registers the desktop fixture, activates the companion on it, and publishes the
/// first perception. Returns the generation that perception carried.
async fn seed_dialogue_activation(actor: &mut Actor) -> Result<u64> {
    actor
        .register_device(w::DeviceChange {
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
        })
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
    let active = actor
        .activate(w::ActivationRequest {
            companion_id: "ene".into(),
            mutation: mutation("dialogue-active", 0),
            device_id: "fixture-desktop".into(),
            ..Default::default()
        })
        .await?;
    actor
        .perception(w::Perception {
            device_id: active.device_id,
            generation: active.generation,
            observation: "foreground fixture only".into(),
            interpretation: "fixture interpretation".into(),
            ..Default::default()
        })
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
    let journal = std::fs::read_to_string(root.path().join("conversations/ene.jsonl"))?;
    assert!(!journal.contains("pinned memory for this prompt only"));
    assert!(!journal.contains("[Current context]"));
    assert!(!journal.contains("foreground fixture only"));
    host.call(move |actor| {
        Box::pin(async move {
            actor
                .perception(w::Perception {
                    device_id: "fixture-desktop".into(),
                    generation,
                    ..Default::default()
                })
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
async fn a_mind_conflict_discards_only_the_mind_update() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (facts, summary, emotion, revision) = host
        .call(|actor| {
            Box::pin(async move {
                seed_journal(actor, "ene", 2).await?;
                let stored = actor
                    .put_mind(w::MindChange {
                        mutation: mutation("reflection-mind", 0),
                        companion_id: "ene".into(),
                        mind: Some(w::Mind {
                            emotion: "calm".into(),
                            relationship: "trusted colleague".into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                // The dialogue moved the mind on after reflection had started.
                actor
                    .commit_reflection(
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
                            visible: std::collections::HashMap::new(),
                            provenance: "conversation:1:2".into(),
                        },
                    )
                    .await?;
                let facts = actor.search_memories(query("ene", "紅茶")).await?;
                let summary = actor
                    .journal("ene")
                    .await?
                    .summary
                    .as_ref()
                    .map(|summary| (summary.through, summary.text.clone()));
                let mind = actor.mind("ene").await?;
                Ok((facts.items.len(), summary, mind.emotion, mind.revision))
            })
        })
        .await?;
    assert_eq!(facts, 1, "the reflected fact still commits");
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
                let stored = actor
                    .put_mind(w::MindChange {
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
                    })
                    .await?;
                actor
                    .commit_reflection(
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
                            visible: std::collections::HashMap::new(),
                            provenance: "conversation:1:1".into(),
                        },
                    )
                    .await?;
                let patched = actor.mind("ene").await?;
                // A reflection that names no field must not write a revision.
                actor
                    .commit_reflection(
                        "ene",
                        crate::memory::ReflectionProgress {
                            through: 2,
                            mind_revision: patched.revision,
                            reflection: reflection("Nothing changed.", Vec::new(), None),
                            visible: std::collections::HashMap::new(),
                            provenance: "conversation:2:2".into(),
                        },
                    )
                    .await?;
                let unnamed = actor.mind("ene").await?;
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
    let (forgotten, control, superseded) = host
        .call(|actor| {
            Box::pin(async move {
                seed_journal(actor, "ene", 2).await?;
                let remembered = actor
                    .change_memory(w::MemoryChange {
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
                    })
                    .await?;
                let _forgotten = actor
                    .change_memory(w::MemoryChange {
                        mutation: mutation("forgotten-forget", remembered.revision),
                        operation: w::memory_change::Operation::Forget.into(),
                        memory: Some(remembered.clone()).into(),
                        ..Default::default()
                    })
                    .await?;
                actor
                    .commit_reflection(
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
                            visible: std::collections::HashMap::new(),
                            provenance: "conversation:1:1".into(),
                        },
                    )
                    .await?;
                let forgotten = actor
                    .search_memories(query("ene", "利用者は紅茶が好き"))
                    .await?;
                let control = actor.search_memories(query("ene", "新しい事実")).await?;
                let superseded = actor.search_memories(query("ene", "全く違う事実")).await?;
                Ok((
                    forgotten
                        .items
                        .into_iter()
                        .map(|memory| (memory.text, memory.importance))
                        .collect::<Vec<_>>(),
                    control.items.len(),
                    superseded.items.len(),
                ))
            })
        })
        .await?;
    assert_eq!(
        forgotten,
        vec![("利用者は紅茶が好き".to_owned(), 0)],
        "a forgotten memory keeps its importance and gains no paraphrase"
    );
    assert_eq!(control, 1);
    assert_eq!(superseded, 0);
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

#[tokio::test]
async fn reflection_supersedes_an_active_memory_it_corrects() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (old, new) = host
        .call(|actor| {
            Box::pin(async move {
                seed_journal(actor, "ene", 2).await?;
                let remembered = actor
                    .change_memory(w::MemoryChange {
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
                    })
                    .await?;
                actor
                    .commit_reflection(
                        "ene",
                        crate::memory::ReflectionProgress {
                            through: 1,
                            mind_revision: 0,
                            reflection: reflection(
                                "The user prefers green tea now.",
                                vec![fact("利用者は緑茶が好き", 6, Some(&remembered.id))],
                                None,
                            ),
                            visible: std::collections::HashMap::new(),
                            provenance: "conversation:1:1".into(),
                        },
                    )
                    .await?;
                let current = actor.search_memories(query("ene", "緑茶")).await?;
                let old = actor.search_memories(query("ene", "紅茶")).await?;
                Ok((old.items, current.items))
            })
        })
        .await?;
    let new = new
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no new memory"))?;
    let old = old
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

#[path = "parity_tests.rs"]
mod parity;

mod screen_tests;
mod voice_tests;
