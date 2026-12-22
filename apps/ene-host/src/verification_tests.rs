use crate::{
    actor::{Actor, Host, id, now},
    approval::Operation,
    error::ApiError,
    testing::{TestActor, TestHost, operation},
};
use anyhow::{Context as _, Result};
use connectrpc::ErrorCode;
use ene_core::policy::PermissionIntent;
use ene_rpc::{self as w, event::Payload, model_selection::Role};

/// Serves `router` on a loopback port; answers the server task and its base URL.
async fn serve(
    router: axum::Router,
) -> Result<(
    tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
    String,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    Ok((
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, router).await
        })),
        base,
    ))
}

/// A host answering through a scripted model server, and the events of its turns.
struct Fixture {
    host: TestHost,
    _server: tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
}

impl Fixture {
    /// Boots a host whose companion's `roles` point at `router`, served on a
    /// loopback port.
    async fn start(router: axum::Router, roles: &[Role]) -> Result<Self> {
        let (server, base) = serve(router).await?;
        let host = TestHost::new().await?;
        let endpoint = format!("{base}/v1");
        let roles = roles.to_vec();
        host.call(move |actor| {
            Box::pin(async move { seed_models(actor, endpoint, &roles, None).await })
        })
        .await?;
        Ok(Self {
            host,
            _server: server,
        })
    }

    async fn finish(self) -> Result<()> {
        self.host.stop().await?;
        Ok(())
    }
}

/// The verdict of the turn that ends next.
async fn verdict(events: &mut tokio::sync::broadcast::Receiver<w::Event>) -> Result<w::TurnState> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            match events.recv().await?.payload {
                Some(Payload::Turn(state)) if state.outcome != w::Outcome::Running => {
                    return Ok::<_, anyhow::Error>(*state);
                }
                _ => {}
            }
        }
    })
    .await?
}

/// One event of a streamed answer.
fn event(delta: &serde_json::Value, finish: Option<&str>) -> String {
    let event = serde_json::json!({
        "id": "fixture",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "fixture",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    format!("data: {event}\n\n")
}

/// The stream of an answer in words.
fn said(text: &str) -> String {
    format!(
        "{}{}data: [DONE]\n\n",
        event(
            &serde_json::json!({"role": "assistant", "content": text}),
            None
        ),
        event(&serde_json::json!({}), Some("stop")),
    )
}

/// The stream of an answer that calls `name` with `arguments`.
fn called(name: &str, arguments: &str) -> String {
    let call = serde_json::json!({
        "index": 0,
        "id": "call-1",
        "type": "function",
        "function": {"name": name, "arguments": arguments},
    });
    format!(
        "{}{}data: [DONE]\n\n",
        event(
            &serde_json::json!({"role": "assistant", "tool_calls": [call]}),
            None
        ),
        event(&serde_json::json!({}), Some("tool_calls")),
    )
}

/// A model answering a script, and what it was asked.
struct Script<R: Copy> {
    replies: Vec<R>,
    asked: std::sync::atomic::AtomicUsize,
    requests: parking_lot::Mutex<Vec<serde_json::Value>>,
}

impl<R: Copy> Script<R> {
    fn new(replies: &[R]) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            replies: replies.to_vec(),
            asked: std::sync::atomic::AtomicUsize::new(0),
            requests: parking_lot::Mutex::new(Vec::new()),
        })
    }

    /// The answer the dialogue's next request is given.
    fn reply(&self) -> R {
        let index = self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.replies[index.min(self.replies.len() - 1)]
    }
}

/// One answer the fixture gives a request.
#[derive(Clone, Copy)]
enum Reply {
    /// Answer in words.
    Say(&'static str),
    /// Call a tool with these arguments.
    Call(&'static str, &'static str),
    /// Refuse the request, as a wrong credential or a broken provider does.
    Fail,
    /// Never answer, so the turn stays in flight until something ends it.
    Hold,
}

/// The requests the dialogue itself makes. A work run a call started answers
/// under a key of its own and is left waiting: its report would start a turn
/// of its own, and these tests read the dialogue's history alone.
const DIALOGUE_KEY: &str = "ene:dialogue";

/// Serves the script's answers on the chat completions route, leaving a
/// request that is not the dialogue's waiting so it reports nothing.
fn scripted_chat(script: std::sync::Arc<Script<Reply>>) -> axum::Router {
    use axum::{Json, response::IntoResponse as _, routing::post};
    use serde_json::Value;

    axum::Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| {
            let script = std::sync::Arc::clone(&script);
            async move {
                if request["prompt_cache_key"] != DIALOGUE_KEY {
                    tokio::time::sleep(std::time::Duration::from_secs(3_600)).await;
                }
                let reply = script.reply();
                script.requests.lock().push(request);
                match reply {
                    Reply::Say(text) => {
                        ([("content-type", "text/event-stream")], said(text)).into_response()
                    }
                    Reply::Call(name, arguments) => (
                        [("content-type", "text/event-stream")],
                        called(name, arguments),
                    )
                        .into_response(),
                    Reply::Fail => (
                        axum::http::StatusCode::UNAUTHORIZED,
                        "the credential was refused",
                    )
                        .into_response(),
                    Reply::Hold => {
                        tokio::time::sleep(std::time::Duration::from_secs(3_600)).await;
                        (axum::http::StatusCode::GATEWAY_TIMEOUT, "").into_response()
                    }
                }
            }
        }),
    )
}

/// Every journalled message as its role and text, in the order it was kept.
async fn journalled(host: &Host) -> Result<Vec<(String, String)>> {
    host.call(|actor| {
        let db = actor.db.clone();
        Box::pin(async move {
            Ok::<_, anyhow::Error>(
                sqlx::query_as(
                    "SELECT role,text FROM conversation_messages WHERE companion_id='ene'
                     ORDER BY position",
                )
                .fetch_all(&db)
                .await?,
            )
        })
    })
    .await
}

/// The streamed reply the chat fixtures answer with.
const REPLY_STREAM: &str = concat!(
    "data: {\"id\":\"reply-1\",\"object\":\"chat.completion.chunk\",\"created\":1,",
    "\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",",
    "\"content\":\"The streamed companion reply\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"reply-1\",\"object\":\"chat.completion.chunk\",\"created\":1,",
    "\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n"
);

/// Registers the audio fixture device and activates each companion on it.
/// Returns the generation of the last activation.
async fn activate_audio_device(actor: &mut Actor, companions: &[&str]) -> Result<u64> {
    crate::device::connect(actor, "test-audio", vec![]).await?;
    let mut generation = 0;
    for companion in companions {
        generation = crate::device::activate(
            actor,
            w::ActivationRequest {
                companion_id: (*companion).into(),
                device_id: "test-audio".into(),
                ..Default::default()
            },
        )
        .await?
        .generation;
    }
    Ok(generation)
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
    // The native store is the point of this test, so it keeps the actor a plain
    // start gives it rather than the session store the shared setup installs.
    let root = tempfile::tempdir()?;
    let account = crate::actor::id();
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call({
        let account = account.clone();
        let secret = Some("fixture-secret".into());
        move |actor| Box::pin(actor.models.write_credential(account, secret))
    })
    .await?;
    host.shutdown.cancel();
    running.await?;

    let (host, running) = Actor::start(root.path().to_owned()).await?;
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
async fn forgotten_memory_stays_searchable_and_erasure_removes_it() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let memory = applied_memory(
        crate::memory::change_memory(actor, remember("Hiking in alpine forests", 10)).await?,
    );
    let forgotten = applied_memory(
        crate::memory::change_memory(
            actor,
            w::MemoryChange {
                operation: w::memory_change::Operation::Forget.into(),
                memory: Some(memory).into(),
                ..Default::default()
            },
        )
        .await?,
    );
    let implicit = crate::memory::recall(actor, "ene", "alpine").await?;
    let explicit = search(actor, "alpine").await?;
    assert_eq!(implicit, [] as [ene_rpc::Memory; 0]);
    assert_eq!(explicit.items.len(), 1);
    crate::memory::change_memory(
        actor,
        w::MemoryChange {
            operation: w::memory_change::Operation::Erase.into(),
            memory: Some(forgotten).into(),
            ..Default::default()
        },
    )
    .await?;
    let explicit = search(actor, "alpine").await?;
    assert_eq!(explicit.items, [] as [ene_rpc::Memory; 0]);
    Ok(())
}

#[tokio::test]
async fn always_allow_answers_the_card_and_saves_an_allow_rule() -> Result<()> {
    let mut host = TestHost::new().await?;
    let action = PermissionIntent::new(
        "fixture",
        "write_note",
        serde_json::from_value(serde_json::json!({"text":"a note"}))?,
    )?;
    let operation = Operation {
        brief: "write a note".into(),
        ..operation(&host, "")
    };
    let confirmation = tokio::spawn({
        let host = host.host.clone();
        let operation = operation.clone();
        let action = action.clone();
        async move { host.authorize(&operation, action).await }
    });
    let card = host.next_card().await?;
    assert_eq!(card.operation, "write_note");
    host.answer(&card, w::approval_answer::Choice::AlwaysAllow)
        .await?;
    confirmation.await??;
    let again = host
        .answer(&card, w::approval_answer::Choice::AlwaysAllow)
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
    host.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_recreated_rule_takes_a_new_revision_and_a_stale_write_is_refused() -> Result<()> {
    let actor = &mut TestActor::new().await?;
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
    actor.delete_rule(delete.clone()).await?;
    actor.delete_rule(delete).await?;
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
}

#[tokio::test]
async fn a_device_dispatch_runs_only_the_approved_call() -> Result<()> {
    let host = TestHost::new().await?;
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
    host.stop().await?;
    Ok(())
}

#[tokio::test]
async fn cancelling_dialogue_removes_its_pending_approval_and_publishes_the_snapshot() -> Result<()>
{
    let actor = &mut TestActor::new().await?;
    let generation = seed_dialogue_activation(actor).await?;
    let cancel = actor.host.shutdown.child_token();
    actor.conversations.turns.insert(
        "ene".into(),
        crate::actor::Turn {
            id: "dialogue".into(),
            cancel: cancel.clone(),
            partial_text: String::new(),
        },
    );
    let action = PermissionIntent::new("fixture-desktop", "body.motion", Default::default())?
        .on_device("fixture-desktop", generation);
    let mut pending = crate::approval::ask(
        actor,
        &Operation {
            companion: "ene".into(),
            run: "dialogue".into(),
            brief: "play a gesture".into(),
            cancel: cancel.clone(),
        },
        action,
    )
    .await?;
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
}

fn streamed_reply_router(
    body: std::sync::Arc<std::sync::Mutex<serde_json::Value>>,
) -> axum::Router {
    use axum::{Router, routing::post};

    Router::new().route(
        "/v1/chat/completions",
        post(move |axum::Json(request): axum::Json<serde_json::Value>| {
            let capture = body.clone();
            async move {
                *capture.lock().expect("recorded model request") = request;
                ([("content-type", "text/event-stream")], REPLY_STREAM)
            }
        }),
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
    let (_fixture, base) = serve(router).await?;
    let mut host = TestHost::new().await?;
    host.call(move |actor| {
        Box::pin(async move {
            seed_streamed_dialogue(actor, base).await?;
            seed_dialogue_activation(actor).await
        })
    })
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
    let (reply, delta) = collect_streamed_reply(&mut host.events).await?;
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
    host.stop().await?;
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

async fn search(actor: &Actor, text: &str) -> Result<w::Memories> {
    let items = crate::memory::search_memories(
        &actor.db,
        &actor.models,
        &query("ene", text),
        &actor.host.shutdown,
    )
    .await?;
    Ok(w::Memories {
        items: crate::memory::visible_memories(actor, "ene", items, true).await?,
        ..Default::default()
    })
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
    let (_fixture, base) = serve(router).await?;
    let mut host = TestHost::new().await?;
    host.call(move |actor| {
        Box::pin(async move {
            seed_streamed_dialogue(actor, base).await?;
            seed_embedding_role(actor).await?;
            actor
                .send(w::SendRequest {
                    companion_id: "ene".into(),
                    text: "Hello".into(),
                    ..Default::default()
                })
                .await?;
            Ok::<_, anyhow::Error>(())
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
    collect_streamed_reply(&mut host.events).await?;
    let prompt = body.lock().unwrap().to_string();
    assert!(prompt.contains("Hello"));
    assert!(!prompt.contains("pinned memory for this prompt only"));
    host.stop().await?;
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
    let (_provider, base) = serve(provider).await?;
    let host = TestHost::new().await?;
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
        let host = host.host.clone();
        async move {
            host.search_memories(query("ene", "pinned memory"), &host.shutdown)
                .await
        }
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
    host.stop().await?;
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
    let actor = &mut TestActor::new().await?;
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
}

#[tokio::test]
async fn a_resent_message_older_than_the_resident_history_is_taken_once() -> Result<()> {
    let mut actor = TestActor::new().await?;
    let request = w::SendRequest {
        companion_id: "ene".into(),
        text: "old request".into(),
        message_id: "draft-1".into(),
        ..Default::default()
    };
    // The message the client already sent, back when a companion answered it.
    // It is journalled here directly: this host has no dialogue model, so a send
    // would fail and take its own message back.
    let turn = id();
    actor
        .append_message(
            "ene",
            ene_core::mind::Message {
                id: turn.clone(),
                turn_id: turn.clone(),
                role: ene_core::mind::Role::User,
                text: request.text.clone(),
                time: now(),
            },
            Some("draft-1".into()),
        )
        .await?;
    seed_journal(&mut actor, "ene", 130).await?;
    actor
        .journal("ene")
        .await?
        .append(ene_core::mind::Record::Summary(ene_core::mind::Summary {
            through: 130,
            text: "summary".into(),
        }))
        .await?;
    let mut actor = actor.restart().await?;
    assert_eq!(actor.send(request.clone()).await?.id, turn);
    assert_eq!(actor.journal("ene").await?.len(), 131);
    Ok(())
}

#[tokio::test]
async fn a_mind_conflict_discards_only_the_mind_update() -> Result<()> {
    let actor = &mut TestActor::new().await?;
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
    assert_eq!(
        search(actor, "紅茶").await?.items.len(),
        1,
        "the reflected fact still commits"
    );
    assert_eq!(summary, Some((2, "Talked about tea.".to_owned())));
    assert_eq!(mind.emotion, "calm", "only the mind update is discarded");
    assert_eq!(mind.revision, 1);
    Ok(())
}

#[tokio::test]
async fn a_partial_mind_patch_keeps_the_fields_it_does_not_name() -> Result<()> {
    let actor = &mut TestActor::new().await?;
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
    assert_eq!(patched.revision, 2);
    assert_eq!(patched.emotion, "cheerful");
    assert_eq!(patched.relationship, "trusted colleague");
    assert_eq!(patched.tendencies, vec!["careful".to_owned()]);
    assert_eq!(patched.interests, vec!["tea".to_owned()]);
    assert_eq!(unnamed.revision, 2, "an empty patch writes nothing");
    assert_eq!(unnamed.emotion, "cheerful");
    Ok(())
}

#[tokio::test]
async fn reflection_cannot_revive_a_forgotten_memory() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    seed_journal(actor, "ene", 2).await?;
    let remembered = applied_memory(
        crate::memory::change_memory(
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
        .await?,
    );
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
    .await?;
    assert_eq!(
        search(actor, "利用者は紅茶が好き")
            .await?
            .items
            .into_iter()
            .map(|memory| (memory.text, memory.importance))
            .collect::<Vec<_>>(),
        vec![("利用者は紅茶が好き".to_owned(), 0)],
        "a forgotten memory keeps its importance and gains no paraphrase"
    );
    assert_eq!(search(actor, "新しい事実").await?.items.len(), 1);
    assert_eq!(search(actor, "全く違う事実").await?.items.len(), 0);
    Ok(())
}

#[tokio::test]
async fn reflection_supersedes_an_active_memory_it_corrects() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    seed_journal(actor, "ene", 2).await?;
    let remembered = applied_memory(
        crate::memory::change_memory(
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
        .await?,
    );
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
    .await?;
    let new = search(actor, "緑茶")
        .await?
        .items
        .first()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no new memory"))?;
    let old = search(actor, "紅茶")
        .await?
        .items
        .into_iter()
        .find(|memory| memory.text == "利用者は紅茶が好き")
        .ok_or_else(|| anyhow::anyhow!("superseded memory missing"))?;
    assert_eq!(old.importance, 2, "a corrected memory is capped at 2");
    assert_eq!(old.superseded_by, new.id);
    assert_eq!(old.revision, 2);
    assert_eq!(new.text, "利用者は緑茶が好き");
    Ok(())
}

#[tokio::test]
async fn a_direct_correction_wins_against_in_flight_reflection() -> Result<()> {
    use w::memory_change::Operation;

    let actor = &mut TestActor::new().await?;
    seed_journal(actor, "ene", 2).await?;
    let original = applied_memory(
        crate::memory::change_memory(actor, remember("The favorite color is red.", 5)).await?,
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
    let replacement: String = sqlx::query_scalar("SELECT superseded_by FROM memories WHERE id=?")
        .bind(&original.id)
        .fetch_one(&mut *db)
        .await?;
    assert_eq!(replacement, corrected.id);
    drop(db);
    assert_eq!(search(actor, "orange").await?.items, []);
    Ok(())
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

#[tokio::test]
async fn the_dialogue_request_carries_its_reasoning_effort() -> Result<()> {
    use std::sync::{Arc, Mutex};

    let body = Arc::new(Mutex::new(serde_json::Value::Null));
    let (_fixture, base) = serve(streamed_reply_router(body.clone())).await?;
    let mut host = TestHost::new().await?;
    host.call(move |actor| Box::pin(async move { seed_streamed_dialogue(actor, base).await }))
        .await?;
    let say = {
        let host = host.host.clone();
        move |text: &'static str| {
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
        }
    };
    say("Hello").await?;
    collect_streamed_reply(&mut host.events).await?;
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
    collect_streamed_reply(&mut host.events).await?;
    let asked = body.lock().expect("captured request").clone();
    assert_eq!(asked["reasoning_effort"], "high", "{asked}");
    assert_eq!(asked["prompt_cache_key"], "ene:dialogue", "{asked}");
    host.stop().await?;
    Ok(())
}

#[tokio::test]
async fn the_committed_turn_offers_the_dialogue_tools() -> Result<()> {
    use std::sync::{Arc, Mutex};

    let body = Arc::new(Mutex::new(serde_json::Value::Null));
    let (_fixture, base) = serve(streamed_reply_router(body.clone())).await?;
    let mut host = TestHost::new().await?;
    host.call(move |actor| Box::pin(async move { seed_streamed_dialogue(actor, base).await }))
        .await?;
    host.call(|actor| {
        Box::pin(actor.send(w::SendRequest {
            companion_id: "ene".into(),
            text: "Hello".into(),
            ..Default::default()
        }))
    })
    .await?;
    collect_streamed_reply(&mut host.events).await?;
    let asked = body.lock().expect("captured request").clone();
    let names: Vec<String> = asked["tools"].as_array().map_or_default(|tools| {
        tools
            .iter()
            .filter_map(|tool| {
                tool.get("function")
                    .and_then(|function| function["name"].as_str())
                    .or_else(|| tool["name"].as_str())
                    .map(str::to_owned)
            })
            .collect()
    });
    for expected in ["work", "schedule", "memory", "skill"] {
        assert!(
            names.iter().any(|name| name == expected),
            "the dialogue request must offer `{expected}`: {names:?}"
        );
    }
    host.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_reasoning_effort_the_model_does_not_offer_is_refused() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    seed_models(
        actor,
        "http://127.0.0.1:9/v1".into(),
        &[Role::Dialogue],
        None,
    )
    .await?;
    // An OpenAI-compatible provider offers the portable middle only.
    choose_dialogue_effort(actor, w::ReasoningEffort::High).await?;
    let refused = choose_dialogue_effort(actor, w::ReasoningEffort::Max)
        .await
        .expect_err("an effort the provider does not offer is refused");
    assert_eq!(
        refused.downcast_ref::<ApiError>().map(|error| error.0),
        Some(ErrorCode::InvalidArgument),
        "{refused}"
    );
    Ok(())
}

/// The Authorization header one captured chat request carried.
fn authorized_reply_router(seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> axum::Router {
    use axum::{Router, routing::post};

    Router::new().route(
        "/v1/chat/completions",
        post(move |headers: axum::http::HeaderMap| {
            let seen = seen.clone();
            async move {
                let authorization = headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                seen.lock()
                    .expect("recorded authorization")
                    .push(authorization);
                ([("content-type", "text/event-stream")], REPLY_STREAM)
            }
        }),
    )
}

#[tokio::test]
async fn a_rewritten_credential_authenticates_the_next_request() -> Result<()> {
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new(Vec::new()));
    let (_fixture, base) = serve(authorized_reply_router(seen.clone())).await?;
    let mut host = TestHost::new().await?;
    let connection_id = host
        .call(move |actor| {
            Box::pin(async move {
                seed_streamed_dialogue(actor, base).await?;
                let companion = actor.companion("ene").await?;
                Ok::<_, anyhow::Error>(companion.models[0].connection_id.clone())
            })
        })
        .await?;
    let rpc = host.host.clone();
    let key = |secret: &'static str| {
        let host = rpc.clone();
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
        let host = rpc.clone();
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
    collect_streamed_reply(&mut host.events).await?;
    key("second-key").await?;
    say("Hello again").await?;
    collect_streamed_reply(&mut host.events).await?;
    let seen = seen.lock().expect("recorded authorization").clone();
    assert_eq!(
        seen,
        vec![
            "Bearer first-key".to_owned(),
            "Bearer second-key".to_owned()
        ]
    );
    host.stop().await?;
    Ok(())
}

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
                        ([("content-type", "text/event-stream")], REPLY_STREAM)
                    }
                }
            }),
        );
    let (_fixture, base) = serve(router).await?;
    let mut host = TestHost::new().await?;
    host.call({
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
                Ok::<_, anyhow::Error>(())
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
    let (reply, _) = collect_streamed_reply(&mut host.events).await?;
    assert_eq!(reply, "The streamed companion reply");
    host.stop().await?;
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
    let actor = &mut TestActor::new().await?;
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
            sqlx::query(statement)
                .bind(companion)
                .execute(&actor.db)
                .await?;
        }
    }
    actor.conversations.reflecting.insert("mika".into(), 1);
    actor
        .delete_companion(w::Id {
            id: "mika".into(),
            ..Default::default()
        })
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
    // Ene keeps all of its rows; Mika's own rows go and its shared fact stays.
    assert_eq!(counts, [1, 1, 2, 1, 2]);
    Ok(())
}
