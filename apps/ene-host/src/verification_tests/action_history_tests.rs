//! What the prompt history shows of the calls a turn made.
//!
//! The journal kept only words, so the companion's past self appeared to start
//! work by saying that it had, and the next turn imitated it. These tests read
//! what the journal keeps of a call, what the next request replays of it, and
//! what stays out of everything but the prompt history.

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

/// The input the fixture is asked to work on, and what the turn that starts the
/// work answers.
const REQUEST: &str = "ブラウザで明日の天気を調べて";
const INSTRUCTION: &str = "明日の天気をブラウザで調べる";
const STARTED: &str = "作業を走らせました。";
const NEXT: &str = "どうなった？";

/// The event a companion answers when the host, not the person, starts it.
const EVENT: &str = "[Touch] The person touched your hand.";

/// The requests the dialogue itself makes. A work run the companion's call
/// started answers under a key of its own, and is left waiting: its report would
/// start a turn of its own, and these tests read the dialogue's history alone.
const DIALOGUE_KEY: &str = "ene:dialogue";

/// One answer the fixture gives a request.
#[derive(Clone, Copy)]
enum Reply {
    /// Call a tool with these arguments.
    Call(&'static str, &'static str),
    /// Answer in words.
    Say(&'static str),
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

    /// The messages of the request that asked the dialogue for `input`, which is
    /// the last thing a request's history leaves for the model to answer.
    fn messages_answering(&self, input: &str) -> Value {
        self.requests
            .lock()
            .iter()
            .rev()
            .find(|request| {
                last_text(request).is_some_and(|text| text.contains(input))
                    && request["prompt_cache_key"] == DIALOGUE_KEY
            })
            .map_or_else(
                || panic!("no request asked for {input}"),
                |request| request["messages"].clone(),
            )
    }
}

/// The text of the last message of a request, which is its input.
fn last_text(request: &Value) -> Option<&str> {
    let messages = request["messages"].as_array()?;
    let content = &messages.last()?["content"];
    content
        .as_str()
        .or_else(|| content.as_array()?.first()?["text"].as_str())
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
                    // reports nothing while the dialogue is read.
                    tokio::time::sleep(Duration::from_secs(3_600)).await;
                }
                let stream = match script.reply() {
                    Reply::Call(name, arguments) => called(name, arguments),
                    Reply::Say(text) => said(text),
                };
                script.requests.lock().push(request);
                ([("content-type", "text/event-stream")], stream).into_response()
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

    /// The verdict of the turn that ends next.
    async fn verdict(&mut self) -> Result<w::TurnState> {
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

/// Sends the person's words, which starts the work they asked for.
async fn send(host: &Host, text: &str) -> Result<String> {
    let text = text.to_owned();
    host.call(move |actor| {
        Box::pin(async move {
            let receipt = actor
                .send(w::SendRequest {
                    companion_id: "ene".into(),
                    text,
                    ..Default::default()
                })
                .await?;
            Ok::<_, anyhow::Error>(receipt.id)
        })
    })
    .await
}

/// Starts a turn from a host event, as a perception report does.
async fn trigger(host: &Host, text: &str) -> Result<()> {
    let text = text.to_owned();
    host.call(move |actor| {
        Box::pin(async move {
            actor.trigger("ene", text).await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await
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

/// The action the journal kept, which is the one message that is not words.
async fn kept_action(host: &Host) -> Result<ene_core::mind::Action> {
    let text = journalled(host)
        .await?
        .into_iter()
        .find(|(role, _)| role == "action")
        .map(|(_, text)| text)
        .expect("the call was journalled");
    Ok(serde_json::from_str(&text)?)
}

/// The calls to `name` a request carries, by the index of the message holding
/// them.
fn calling(messages: &Value, name: &str) -> Vec<usize> {
    messages
        .as_array()
        .expect("the request carries messages")
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message["tool_calls"]
                .as_array()
                .is_some_and(|calls| calls.iter().any(|call| call["function"]["name"] == name))
        })
        .map(|(index, _)| index)
        .collect()
}

/// The work a turn started is in the journal, and the next turn reads it as the
/// call it was, followed by its result, before its own input.
#[tokio::test]
async fn a_call_a_turn_made_is_the_next_turns_history() -> Result<()> {
    let script = Script::new(&[
        Reply::Call(
            "work",
            r#"{"action":"start","instruction":"明日の天気をブラウザで調べる"}"#,
        ),
        Reply::Say(STARTED),
        Reply::Say("まだ調べているところだよ。"),
    ]);
    let mut fixture = Fixture::start(script.clone()).await?;
    let first = send(&fixture.host, REQUEST).await?;
    let verdict = fixture.verdict().await?;
    assert_eq!(verdict.turn_id, first);
    assert_eq!(verdict.outcome, w::Outcome::Completed);

    // The turn kept the call it made, beside the words it said.
    let kept = journalled(&fixture.host).await?;
    let roles: Vec<&str> = kept.iter().map(|(role, _)| role.as_str()).collect();
    assert_eq!(roles, ["user", "action", "assistant"]);
    let action = kept_action(&fixture.host).await?;
    assert_eq!(action.call, "call-1");
    assert_eq!(action.tool, "work");
    assert_eq!(action.arguments["action"], "start");
    assert_eq!(action.arguments["instruction"], INSTRUCTION);
    assert!(
        action.output.contains("sessionId"),
        "what the call answered is kept: {}",
        action.output
    );

    let second = send(&fixture.host, NEXT).await?;
    assert_eq!(fixture.verdict().await?.turn_id, second);

    // The next request shows the call and its result where they happened.
    let messages = script.messages_answering(NEXT);
    let calls = calling(&messages, "work");
    assert_eq!(calls.len(), 1, "the call reaches the next turn: {messages}");
    let call = &messages[calls[0]]["tool_calls"][0];
    assert!(
        call["function"]["arguments"]
            .as_str()
            .is_some_and(|arguments| arguments.contains(r#""action":"start""#)),
        "the call carries the arguments it was made with: {call}"
    );
    let result = &messages[calls[0] + 1];
    assert_eq!(result["role"], "tool", "the result follows its call");
    assert_eq!(result["tool_call_id"], call["id"]);
    assert_eq!(result["content"], Value::String(action.output));
    // The words the turn said follow its call, and the input comes last.
    assert_eq!(
        messages[calls[0] + 2]["content"],
        Value::String(STARTED.into()),
        "{messages}"
    );
    assert!(
        last_text(&json!({ "messages": messages })).is_some_and(|input| input.contains(NEXT)),
        "the latest input follows the history: {messages}"
    );
    fixture.finish().await?;
    Ok(())
}

/// A turn that was not given `work` reads no call to it, even though the
/// journal holds one, and it keeps what actually started it.
#[tokio::test]
async fn a_turn_without_the_tool_carries_no_call_and_keeps_its_own_input() -> Result<()> {
    let script = Script::new(&[
        Reply::Call(
            "work",
            r#"{"action":"start","instruction":"明日の天気をブラウザで調べる"}"#,
        ),
        Reply::Say(STARTED),
        Reply::Say("はい。"),
    ]);
    let mut fixture = Fixture::start(script.clone()).await?;
    let first = send(&fixture.host, REQUEST).await?;
    assert_eq!(fixture.verdict().await?.turn_id, first);

    trigger(&fixture.host, EVENT).await?;
    assert_eq!(fixture.verdict().await?.outcome, w::Outcome::Completed);

    // The event turn was given no tool of its own, so the call the journal holds
    // stays out of its history.
    let messages = script.messages_answering(EVENT);
    assert!(
        calling(&messages, "work").is_empty(),
        "a turn without the tool carries no call to it: {messages}"
    );
    // What started the turn is what the journal keeps of it, not a placeholder.
    let kept = journalled(&fixture.host).await?;
    let trigger = kept
        .iter()
        .find(|(role, _)| role == "trigger")
        .map(|(_, text)| text.as_str())
        .expect("the event turn kept what started it");
    assert_eq!(trigger, EVENT);
    fixture.finish().await?;
    Ok(())
}

/// The calls a turn made reach no client and no reflection.
#[tokio::test]
async fn a_call_stays_out_of_what_a_client_and_the_reflection_read() -> Result<()> {
    let script = Script::new(&[
        Reply::Call(
            "work",
            r#"{"action":"start","instruction":"明日の天気をブラウザで調べる"}"#,
        ),
        Reply::Say(STARTED),
    ]);
    let mut fixture = Fixture::start(script.clone()).await?;
    let first = send(&fixture.host, REQUEST).await?;
    assert_eq!(fixture.verdict().await?.turn_id, first);
    let text = serde_json::to_string(&kept_action(&fixture.host).await?)?;

    let history = fixture
        .host
        .call(|actor| {
            Box::pin(actor.history(w::HistoryRequest {
                companion_id: "ene".into(),
                limit: 100,
                ..Default::default()
            }))
        })
        .await?;
    let said: Vec<&str> = history
        .messages
        .iter()
        .filter(|message| message.turn_id == first)
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(
        said,
        [REQUEST, STARTED],
        "a client reads what the companion said"
    );
    assert!(
        history.messages.iter().all(|message| message.text != text),
        "no client reads the call"
    );

    let reflection = fixture
        .host
        .call(|actor| {
            Box::pin(async move {
                let journal = actor.journal("ene").await?;
                Ok::<_, anyhow::Error>(journal.reflection_messages(100_000).await?.0)
            })
        })
        .await?;
    assert!(
        reflection
            .iter()
            .all(|message| message.role != ene_core::mind::Role::Action),
        "reflection reads no call"
    );
    assert!(
        reflection.iter().all(|message| message.text != text),
        "reflection reads no call"
    );
    fixture.finish().await?;
    Ok(())
}
