//! The models a test scripts: one server on a loopback port that answers the
//! way the host asks, and everything it was asked.

use crate::testing::{Serving, serve, until};
use anyhow::{Context as _, Result};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::State as Extract,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::post,
};
use ene_rpc::model_selection::Role;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

/// How many characters of a paced answer arrive at a time.
const PIECE_CHARS: usize = 8;

/// Models that answer from a script, and everything they were asked.
pub(crate) struct Scripted {
    /// The OpenAI-compatible endpoint every role is assigned to.
    pub endpoint: String,
    state: Arc<State>,
    _serving: Serving,
}

impl Scripted {
    pub(crate) async fn start() -> Result<Self> {
        let state = Arc::new(State::default());
        let router = axum::Router::new()
            .route("/v1/chat/completions", post(chat))
            .route("/v1/embeddings", post(embeddings))
            .route("/v1/audio/transcriptions", post(transcription))
            .route("/v1/audio/speech", post(speech))
            .with_state(Arc::clone(&state));
        let (serving, base) = serve(router).await?;
        Ok(Self {
            endpoint: format!("{base}/v1"),
            state,
            _serving: serving,
        })
    }

    /// What the calls of `role` are answered with, in order; the last answer also
    /// serves every call after it. A role nothing was scripted for is never
    /// answered, so work a turn starts reports nothing behind the test's back.
    pub(crate) fn answer(&self, role: Role, replies: impl IntoIterator<Item = Reply>) {
        let replies = replies.into_iter().collect();
        self.state.script.lock().insert(role, replies);
    }

    /// What was asked of `role` so far.
    pub(crate) fn asked(&self, role: Role) -> Vec<Request> {
        let asked = self.state.asked.lock();
        let of_role = asked.iter().filter(|(served, _)| *served == role);
        of_role.map(|(_, request)| request.clone()).collect()
    }

    /// What was asked of `role` last.
    pub(crate) fn last(&self, role: Role) -> Result<Request> {
        let last = self.asked(role).pop();
        last.with_context(|| format!("nobody asked {role:?}"))
    }

    /// Waits until `role` was asked `count` times, and answers those requests.
    pub(crate) async fn until_asked(&self, role: Role, count: usize) -> Result<Vec<Request>> {
        until(async || {
            let asked = self.asked(role);
            Ok((asked.len() >= count).then_some(asked))
        })
        .await
    }
}

/// One answer of a model.
#[derive(Clone)]
pub(crate) struct Reply {
    kind: Kind,
    after: Duration,
    pace: Option<Duration>,
}

#[derive(Clone)]
enum Kind {
    /// What a language model writes, or a recognizer hears.
    Words {
        text: String,
        call: Option<(Tool, Value)>,
    },
    /// What a speech engine says, in this many pieces of this many bytes.
    Sound {
        pieces: usize,
        bytes: usize,
    },
    Refusal,
}

/// The tool an answer calls.
#[derive(Clone)]
enum Tool {
    Named(String),
    /// The first one the request offers whose name starts like this.
    Offered(String),
}

impl Reply {
    pub(crate) fn say(text: impl Into<String>) -> Self {
        Self::of(Kind::Words {
            text: text.into(),
            call: None,
        })
    }

    pub(crate) fn call(tool: &str, arguments: Value) -> Self {
        Self::say_then_call("", tool, arguments)
    }

    /// Says this and then calls the tool, in one answer.
    pub(crate) fn say_then_call(text: &str, tool: &str, arguments: Value) -> Self {
        Self::of(Kind::Words {
            text: text.into(),
            call: Some((Tool::Named(tool.into()), arguments)),
        })
    }

    /// Calls the first tool whose name starts with `prefix`, which is how a test
    /// calls a capability or a plugin whose name the host chose.
    pub(crate) fn call_offered(prefix: &str, arguments: Value) -> Self {
        Self::of(Kind::Words {
            text: String::new(),
            call: Some((Tool::Offered(prefix.into()), arguments)),
        })
    }

    /// Says a sentence as `bytes` of audio.
    pub(crate) fn sound(bytes: usize) -> Self {
        Self::sound_in(1, bytes)
    }

    /// Says a sentence as so many pieces of `bytes` of audio each.
    pub(crate) fn sound_in(pieces: usize, bytes: usize) -> Self {
        Self::of(Kind::Sound { pieces, bytes })
    }

    /// Refuses the request, as a wrong key does.
    pub(crate) fn refuse() -> Self {
        Self::of(Kind::Refusal)
    }

    /// Never answers, so whoever asked waits until something ends it.
    pub(crate) fn hold() -> Self {
        Self::refuse().after(Duration::MAX)
    }

    /// Starts the answer only after this long.
    pub(crate) fn after(self, delay: Duration) -> Self {
        Self {
            after: delay,
            ..self
        }
    }

    /// Writes the answer a piece at a time, `gap` apart, so what reads it does
    /// while the model is still writing.
    pub(crate) fn paced(self, gap: Duration) -> Self {
        Self {
            pace: Some(gap),
            ..self
        }
    }

    fn of(kind: Kind) -> Self {
        Self {
            kind,
            after: Duration::ZERO,
            pace: None,
        }
    }
}

/// One request as a model received it.
#[derive(Clone)]
pub(crate) struct Request {
    pub at: Instant,
    pub body: Value,
    /// What the call was signed with, as the provider read it.
    pub auth: String,
    answer: Arc<Mutex<Answer>>,
}

/// What became of the answer to a request.
#[derive(Clone, Copy, Default)]
enum Answer {
    #[default]
    Writing,
    Written(Instant),
    /// The host hung up before the end.
    Dropped,
}

impl Request {
    /// When the answer was written to its end, once it is.
    pub(crate) fn answered(&self) -> Option<Instant> {
        match *self.answer.lock() {
            Answer::Written(at) => Some(at),
            Answer::Writing | Answer::Dropped => None,
        }
    }

    /// Whether the host hung up before the end of the answer.
    pub(crate) fn dropped(&self) -> bool {
        matches!(*self.answer.lock(), Answer::Dropped)
    }

    /// The messages the request carried, as the model read them.
    pub(crate) fn messages(&self) -> &[Value] {
        self.body["messages"].as_array().map_or(&[], Vec::as_slice)
    }

    /// The names of the tools the request offered.
    pub(crate) fn tools(&self) -> Vec<&str> {
        offered(&self.body).collect()
    }

    /// The text of the last message, which is the input the model is answering,
    /// or the sentence an engine was asked to say.
    pub(crate) fn input(&self) -> &str {
        if let Some(sentence) = self.body["input"].as_str() {
            return sentence;
        }
        let last = self.messages().last().map(|message| &message["content"]);
        last.and_then(|content| {
            content
                .as_str()
                .or_else(|| content.as_array()?.first()?["text"].as_str())
        })
        .unwrap_or_default()
    }
}

/// Held while an answer is written. Letting go of it before the end is the host
/// hanging up.
struct Writing(Arc<Mutex<Answer>>);

impl Writing {
    fn over(self) {
        *self.0.lock() = Answer::Written(Instant::now());
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        let mut answer = self.0.lock();
        if let Answer::Writing = *answer {
            *answer = Answer::Dropped;
        }
    }
}

#[derive(Default)]
struct State {
    script: Mutex<HashMap<Role, VecDeque<Reply>>>,
    asked: Mutex<Vec<(Role, Request)>>,
}

impl State {
    /// Records a request for `role`, and answers how it is answered once it is
    /// time to.
    async fn receive(&self, role: Role, headers: &HeaderMap, body: &Value) -> (Writing, Reply) {
        let answer = Arc::<Mutex<Answer>>::default();
        let auth = headers.get(header::AUTHORIZATION);
        let request = Request {
            at: Instant::now(),
            body: body.clone(),
            auth: auth
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned(),
            answer: Arc::clone(&answer),
        };
        self.asked.lock().push((role, request));
        let writing = Writing(answer);
        let Some(reply) = self.next(role) else {
            return std::future::pending().await;
        };
        tokio::time::sleep(reply.after).await;
        (writing, reply)
    }

    /// The answer the script of `role` has next.
    fn next(&self, role: Role) -> Option<Reply> {
        let mut script = self.script.lock();
        let replies = script.get_mut(&role)?;
        if replies.len() > 1 {
            replies.pop_front()
        } else {
            replies.front().cloned()
        }
    }
}

/// The role a chat request is for, which the host names at the end of its prompt
/// cache key: `<companion>:<role>`, or the role alone for what is asked on
/// nobody's behalf.
fn chat_role(request: &Value) -> Role {
    let key = request["prompt_cache_key"].as_str().unwrap_or_default();
    let name = key.rsplit(':').next();
    let mut roles = Role::ASSIGNABLE.iter().copied();
    roles
        .find(|role| Some(role.name()) == name)
        .unwrap_or_default()
}

/// The names of the tools `request` offers.
fn offered(request: &Value) -> impl Iterator<Item = &str> {
    let tools = request["tools"].as_array().into_iter().flatten();
    tools.filter_map(|tool| tool["function"]["name"].as_str())
}

/// A tool call as an answer carries it.
fn tool_call(tool: &Tool, arguments: &Value, request: &Value) -> Value {
    let name = match tool {
        Tool::Named(name) => name,
        Tool::Offered(prefix) => offered(request)
            .find(|name| name.starts_with(prefix))
            .unwrap_or(prefix),
    };
    json!({
        "index": 0,
        "id": "call-1",
        "type": "function",
        "function": {"name": name, "arguments": arguments.to_string()},
    })
}

async fn chat(
    Extract(state): Extract<Arc<State>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let (writing, reply) = state.receive(chat_role(&request), &headers, &request).await;
    let Kind::Words { text, call } = reply.kind else {
        return refused(writing);
    };
    let calls: Vec<Value> = call
        .iter()
        .map(|(tool, arguments)| tool_call(tool, arguments, &request))
        .collect();
    if request["stream"] == true {
        streamed(&text, &calls, reply.pace, writing)
    } else {
        writing.over();
        let message = json!({"role": "assistant", "content": text, "tool_calls": calls});
        let choice = json!({"index": 0, "finish_reason": "stop", "message": message});
        Json(json!({
            "id": "fixture",
            "object": "chat.completion",
            "created": 1,
            "model": "fixture",
            "choices": [choice],
        }))
        .into_response()
    }
}

/// One answer as the stream of events that writes it.
fn streamed(text: &str, calls: &[Value], pace: Option<Duration>, writing: Writing) -> Response {
    let characters: Vec<char> = text.chars().collect();
    let pieces = characters.chunks(match pace {
        Some(_) => PIECE_CHARS,
        None => characters.len().max(1),
    });
    let mut deltas: Vec<Value> = pieces
        .map(|piece| json!({"role": "assistant", "content": String::from_iter(piece)}))
        .collect();
    if !calls.is_empty() {
        deltas.push(json!({"role": "assistant", "tool_calls": calls}));
    }
    let finish = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let mut frames: Vec<String> = deltas.iter().map(|delta| frame(delta, None)).collect();
    frames.push(frame(&json!({}), Some(finish)));
    frames.push("data: [DONE]\n\n".into());
    let frames = frames.into_iter().map(Bytes::from).collect();
    body("text/event-stream", frames, pace, writing)
}

/// One event of a streamed answer.
fn frame(delta: &Value, finish: Option<&str>) -> String {
    let event = json!({
        "id": "fixture",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "fixture",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    format!("data: {event}\n\n")
}

async fn embeddings(
    Extract(state): Extract<Arc<State>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let (writing, reply) = state.receive(Role::Embedding, &headers, &request).await;
    if let Kind::Refusal = reply.kind {
        return refused(writing);
    }
    // The width is the provider's to decide while nobody pinned one, and recall
    // reads it from the answer.
    let inputs = request["input"].as_array().map_or(1, Vec::len);
    let data: Vec<Value> = (0..inputs)
        .map(|index| json!({"object": "embedding", "index": index, "embedding": vec![0.5; 8]}))
        .collect();
    writing.over();
    Json(json!({
        "object": "list",
        "model": "fixture",
        "usage": {"prompt_tokens": 1, "total_tokens": 1},
        "data": data,
    }))
    .into_response()
}

async fn transcription(
    Extract(state): Extract<Arc<State>>,
    headers: HeaderMap,
    recording: Bytes,
) -> Response {
    let request = &Value::Null;
    let (writing, reply) = state.receive(Role::Transcription, &headers, request).await;
    // The recording reaches the engine as the WAV the host captures, which is
    // what every transcription provider is given.
    let recorded = recording.windows(4).any(|window| window == b"RIFF");
    match reply.kind {
        Kind::Words { text, .. } if recorded => {
            writing.over();
            Json(json!({ "text": text })).into_response()
        }
        _ => refused(writing),
    }
}

/// Says a sentence at a sample level of its own, one higher for each sentence
/// asked for, so the audio a device hears tells the sentences apart.
async fn speech(
    Extract(state): Extract<Arc<State>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let (writing, reply) = state.receive(Role::Synthesis, &headers, &request).await;
    let Kind::Sound { pieces, bytes } = reply.kind else {
        return refused(writing);
    };
    let asked = state.asked.lock();
    let sentences = asked.iter().filter(|(role, _)| *role == Role::Synthesis);
    let level = u8::try_from(sentences.count()).unwrap_or(u8::MAX);
    drop(asked);
    let pieces = vec![Bytes::from(vec![level; bytes]); pieces];
    body("application/octet-stream", pieces, reply.pace, writing)
}

/// Answers `pieces` one after another, `pace` apart.
fn body(
    content_type: &'static str,
    pieces: Vec<Bytes>,
    pace: Option<Duration>,
    writing: Writing,
) -> Response {
    let stream = async_stream::stream! {
        for piece in pieces {
            yield Ok::<_, std::io::Error>(piece);
            if let Some(gap) = pace {
                tokio::time::sleep(gap).await;
            }
        }
        writing.over();
    };
    (
        [(header::CONTENT_TYPE, content_type)],
        Body::from_stream(stream),
    )
        .into_response()
}

fn refused(writing: Writing) -> Response {
    writing.over();
    (StatusCode::UNAUTHORIZED, "the credential was refused").into_response()
}
