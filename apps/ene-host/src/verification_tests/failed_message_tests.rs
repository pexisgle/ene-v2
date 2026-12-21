//! The typed message of a turn that failed before anything answered it.
//!
//! The host journals the person's words before it starts the turn, so a
//! provider that refused, or a companion with no dialogue model, used to leave
//! them behind: the person sent them again and the model read them twice. These
//! tests read what the host takes back, what it keeps, and what the resend
//! costs.

use super::*;

use axum::{Json, Router, response::IntoResponse as _, routing::post};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const REQUEST: &str = "画面を見て";
const ANSWER: &str = "見ました。";
const NEXT: &str = "やっぱりやめて";

/// The requests the dialogue itself makes. A work run a call started answers
/// under a key of its own, and is left waiting.
const DIALOGUE_KEY: &str = "ene:dialogue";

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

/// A model answering a script, and what it was asked.
struct Script {
    replies: Vec<Reply>,
    asked: AtomicUsize,
    requests: parking_lot::Mutex<Vec<Value>>,
}

impl Script {
    fn new(replies: &[Reply]) -> Arc<Self> {
        Arc::new(Self {
            replies: replies.to_vec(),
            asked: AtomicUsize::new(0),
            requests: parking_lot::Mutex::new(Vec::new()),
        })
    }

    /// The answer the dialogue's next request is given.
    fn reply(&self) -> Reply {
        let index = self.asked.fetch_add(1, Ordering::SeqCst);
        self.replies[index.min(self.replies.len() - 1)]
    }

    /// What the dialogue asked last, as the model read it.
    fn asked_with(&self, input: &str) -> Option<String> {
        self.requests
            .lock()
            .iter()
            .rev()
            .find(|request| {
                request["prompt_cache_key"] == DIALOGUE_KEY && request.to_string().contains(input)
            })
            .map(Value::to_string)
    }
}

/// One event of a streamed answer.
fn event(delta: &Value, finish: Option<&str>) -> String {
    let event = json!({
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
        event(&json!({"role": "assistant", "content": text}), None),
        event(&json!({}), Some("stop")),
    )
}

/// The stream of an answer that calls `name` with `arguments`.
fn called(name: &str, arguments: &str) -> String {
    let call = json!({
        "index": 0,
        "id": "call-1",
        "type": "function",
        "function": {"name": name, "arguments": arguments},
    });
    format!(
        "{}{}data: [DONE]\n\n",
        event(&json!({"role": "assistant", "tool_calls": [call]}), None),
        event(&json!({}), Some("tool_calls")),
    )
}

fn scripted_chat(script: Arc<Script>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| {
            let script = Arc::clone(&script);
            async move {
                if request["prompt_cache_key"] != DIALOGUE_KEY {
                    // The work run the turn started: it is left waiting, so it
                    // answers nothing while the dialogue is read.
                    tokio::time::sleep(Duration::from_secs(3_600)).await;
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
                        tokio::time::sleep(Duration::from_secs(3_600)).await;
                        (axum::http::StatusCode::GATEWAY_TIMEOUT, "").into_response()
                    }
                }
            }
        }),
    )
}

/// A host answering through the scripted fixture, and the events of its turns.
struct Fixture {
    host: Host,
    running: tokio::task::JoinHandle<()>,
    events: tokio::sync::broadcast::Receiver<w::Event>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    _root: tempfile::TempDir,
}

impl Fixture {
    async fn start(script: Arc<Script>) -> Result<Self> {
        let (server, base) = serve(scripted_chat(script)).await?;
        let root = tempfile::tempdir()?;
        let (host, running) = start(root.path()).await?;
        let endpoint = format!("{base}/v1");
        let events = host
            .call(move |actor| {
                Box::pin(async move {
                    seed_models(actor, endpoint, &[Role::Dialogue], None).await?;
                    Ok::<_, anyhow::Error>(actor.events.subscribe())
                })
            })
            .await?;
        Ok(Self {
            host,
            running,
            events,
            server,
            _root: root,
        })
    }

    async fn finish(self) -> Result<()> {
        stop(&self.host, self.running).await?;
        self.server.abort();
        Ok(())
    }

    /// The state of the turn that ends next.
    async fn ended(&mut self) -> Result<w::TurnState> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match self.events.recv().await?.payload {
                    Some(Payload::Turn(state)) if state.outcome != w::Outcome::Running => {
                        return Ok::<_, anyhow::Error>(*state);
                    }
                    _ => {}
                }
            }
        })
        .await?
    }
}

/// Sends the person's words under the id a client chose for them.
async fn send(host: &Host, message_id: &str, text: &str) -> Result<String> {
    let request = w::SendRequest {
        companion_id: "ene".into(),
        text: text.into(),
        message_id: message_id.into(),
        ..Default::default()
    };
    let receipt = host
        .call(move |actor| Box::pin(actor.send(request)))
        .await?;
    Ok(receipt.id)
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

/// Waits until the model was asked at least `count` times.
async fn asked(script: &Script, count: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while script.asked.load(Ordering::SeqCst) < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the model was never asked")?;
    Ok(())
}

/// A refused request takes the words back, and the resend under the same id is
/// a new turn the model reads once.
#[tokio::test]
async fn a_provider_failure_gives_the_message_back_and_the_resend_is_read_once() -> Result<()> {
    let script = Script::new(&[Reply::Fail, Reply::Say(ANSWER)]);
    let mut fixture = Fixture::start(script.clone()).await?;
    let first = send(&fixture.host, "client-1", REQUEST).await?;
    let failed = fixture.ended().await?;
    assert_eq!(failed.turn_id, first);
    assert_eq!(failed.outcome, w::Outcome::Failed);
    assert_eq!(failed.retracted_text.as_deref(), Some(REQUEST));
    assert!(
        journalled(&fixture.host).await?.is_empty(),
        "the words are not left behind"
    );

    // The acceptance went with the message, so the same id is a new turn.
    let again = send(&fixture.host, "client-1", REQUEST).await?;
    assert_ne!(again, first, "the retracted message was accepted again");
    let completed = fixture.ended().await?;
    assert_eq!(completed.turn_id, again);
    assert_eq!(completed.outcome, w::Outcome::Completed);
    assert_eq!(completed.retracted_text, None);
    let kept = journalled(&fixture.host).await?;
    assert_eq!(
        kept,
        [
            ("user".to_owned(), REQUEST.to_owned()),
            ("assistant".to_owned(), ANSWER.to_owned())
        ]
    );
    let request = script
        .asked_with(REQUEST)
        .context("the resend reached no model")?;
    assert_eq!(
        request.matches(REQUEST).count(),
        1,
        "the model read the words once: {request}"
    );
    fixture.finish().await?;
    Ok(())
}

/// A call the turn journalled keeps its message: the turn did something, so its
/// words are part of what happened.
#[tokio::test]
async fn a_failure_after_a_journalled_call_keeps_the_message() -> Result<()> {
    let script = Script::new(&[
        Reply::Call("work", r#"{"action":"start","instruction":"画面を見る"}"#),
        Reply::Fail,
    ]);
    let mut fixture = Fixture::start(script.clone()).await?;
    let first = send(&fixture.host, "client-1", REQUEST).await?;
    let failed = fixture.ended().await?;
    assert_eq!(failed.turn_id, first);
    assert_eq!(failed.outcome, w::Outcome::Failed);
    assert_eq!(
        failed.retracted_text, None,
        "a turn that called a tool keeps what it answered"
    );
    let kept: Vec<String> = journalled(&fixture.host)
        .await?
        .into_iter()
        .map(|(role, _)| role)
        .collect();
    assert_eq!(kept, ["user", "action"]);
    fixture.finish().await?;
    Ok(())
}

/// A turn the next message superseded was not a failure: its words stay, and
/// nothing is offered to be sent again.
#[tokio::test]
async fn a_superseded_turn_keeps_its_message() -> Result<()> {
    let script = Script::new(&[Reply::Hold, Reply::Say(ANSWER)]);
    let mut fixture = Fixture::start(script.clone()).await?;
    let first = send(&fixture.host, "client-1", REQUEST).await?;
    asked(&script, 1).await?;
    let second = send(&fixture.host, "client-2", NEXT).await?;

    let stopped = fixture.ended().await?;
    assert_eq!(stopped.turn_id, first);
    assert_eq!(stopped.outcome, w::Outcome::Stopped);
    assert_eq!(stopped.retracted_text, None);
    let completed = fixture.ended().await?;
    assert_eq!(completed.turn_id, second);
    assert_eq!(completed.outcome, w::Outcome::Completed);

    let kept: Vec<(String, String)> = journalled(&fixture.host).await?;
    assert_eq!(
        kept,
        [
            ("user".to_owned(), REQUEST.to_owned()),
            ("user".to_owned(), NEXT.to_owned()),
            ("assistant".to_owned(), ANSWER.to_owned())
        ],
        "both messages stay in the order they were said"
    );
    fixture.finish().await?;
    Ok(())
}

/// A companion with no dialogue model never answers the message either, so it
/// comes back instead of waiting in the history for a resend.
#[tokio::test]
async fn a_message_answered_by_no_dialogue_model_comes_back() -> Result<()> {
    let (_root, host, running) = boot().await?;
    let mut events = host
        .call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
        .await?;
    let first = send(&host, "client-1", REQUEST).await?;
    let failed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await?.payload {
                Some(Payload::Turn(state)) if state.outcome != w::Outcome::Running => {
                    return Ok::<_, anyhow::Error>(*state);
                }
                _ => {}
            }
        }
    })
    .await??;
    assert_eq!(failed.turn_id, first);
    assert_eq!(failed.outcome, w::Outcome::Failed);
    assert_eq!(failed.retracted_text.as_deref(), Some(REQUEST));
    assert!(
        journalled(&host).await?.is_empty(),
        "the words are not left behind"
    );
    stop(&host, running).await?;
    Ok(())
}
