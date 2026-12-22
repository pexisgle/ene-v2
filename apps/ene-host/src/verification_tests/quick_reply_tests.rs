//! The two-stage spoken turn: a quick reply answers at once, then the head
//! answers what the companion just said.
//!
//! Every test here drives the turn the microphone path drives - one companion
//! hearing a transcript, with the trace of the spoken turn - and reads the two
//! model requests the fixture recorded, the text deltas the client saw and the
//! messages the journal kept.

use super::*;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// The model the fixture answers quick reply requests on, which is how one
/// fixture tells the turn's two stages apart.
const QUICK_REPLY_MODEL: &str = "quick_reply-fixture";

/// What the quick reply and the head answer in the common fixture.
const QUICK_REPLY_REPLY: &str = "わかった、見てみるね。";
const HEAD_REPLY: &str = "調べたところ、明日は晴れのようです。";

/// What the head's latest input introduces the quick reply it already spoke
/// with.
const QUICK_REPLY_ECHO: &str = "[あなたが既に口にした即答]";

/// How the fixture answers the requests of one stage.
#[derive(Clone, Copy)]
enum Answer {
    /// Stream this text at once.
    Now(&'static str),
    /// Stream this text only once `delay` has passed.
    Late(Duration, &'static str),
    /// Search the memories at once, then stream this text once `delay` has
    /// passed.
    Act(Duration, &'static str),
    /// Fail the request.
    Fail,
}

/// One request the fixture answered.
#[derive(Clone)]
struct Asked {
    model: String,
    tools: Vec<String>,
    messages: String,
}

/// The chat fixture's script, and what it heard while answering it.
struct Script {
    quick_reply: Answer,
    head: Answer,
    asked: parking_lot::Mutex<Vec<Asked>>,
    arrived: parking_lot::Mutex<Vec<Instant>>,
}

impl Script {
    fn new(quick_reply: Answer, head: Answer) -> Arc<Self> {
        Arc::new(Self {
            quick_reply,
            head,
            asked: parking_lot::Mutex::new(Vec::new()),
            arrived: parking_lot::Mutex::new(Vec::new()),
        })
    }

    /// Records one request and answers it as the script says.
    async fn answer(&self, request: serde_json::Value) -> axum::response::Response {
        use axum::response::IntoResponse;
        let model = request["model"].as_str().unwrap_or_default().to_owned();
        let tools = request["tools"].as_array().map_or_default(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        });
        self.asked.lock().push(Asked {
            model: model.clone(),
            tools,
            messages: request["messages"].to_string(),
        });
        self.arrived.lock().push(Instant::now());
        let answer = if model == QUICK_REPLY_MODEL {
            self.quick_reply
        } else {
            self.head
        };
        let acted = request["messages"].to_string().contains(r#""role":"tool""#);
        let (text, delay) = match answer {
            Answer::Act(..) if !acted => {
                return ([("content-type", "text/event-stream")], search_call()).into_response();
            }
            Answer::Now(text) => (Some(text), None),
            Answer::Late(delay, text) | Answer::Act(delay, text) => (Some(text), Some(delay)),
            Answer::Fail => (None, None),
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        match text {
            Some(text) => ([("content-type", "text/event-stream")], sse(text)).into_response(),
            None => (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "fixture failure",
            )
                .into_response(),
        }
    }
}

/// The event stream one fixture answer arrives in.
fn sse(text: &str) -> String {
    let chunk = |delta: serde_json::Value, finish: Option<&str>| {
        let event = serde_json::json!({
            "id": "fixture",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "fixture",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        });
        format!("data: {event}\n\n")
    };
    format!(
        "{}{}{}",
        chunk(
            serde_json::json!({"role": "assistant", "content": text}),
            None
        ),
        chunk(serde_json::json!({}), Some("stop")),
        "data: [DONE]\n\n"
    )
}

/// The event stream of an answer that searches the memories.
fn search_call() -> String {
    let call = serde_json::json!({
        "index": 0,
        "id": "call-1",
        "type": "function",
        "function": {"name": "memory", "arguments": r#"{"action":"search","text":"雨"}"#},
    });
    let event = |delta: serde_json::Value, finish: Option<&str>| {
        let event = serde_json::json!({
            "id": "fixture",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "fixture",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        });
        format!("data: {event}\n\n")
    };
    format!(
        "{}{}data: [DONE]\n\n",
        event(
            serde_json::json!({"role": "assistant", "tool_calls": [call]}),
            None
        ),
        event(serde_json::json!({}), Some("tool_calls")),
    )
}

fn scripted_chat(script: Arc<Script>) -> axum::Router {
    use axum::{Json, Router, routing::post};

    Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<serde_json::Value>| {
            let script = Arc::clone(&script);
            async move { script.answer(request).await }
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
    async fn finish(self) -> Result<()> {
        stop(&self.host, self.running).await?;
        self.server.abort();
        Ok(())
    }
}

/// Points every role of the fixture companion at one connection, and answers
/// the quick reply role on a model of its own.
async fn seed_two_stage(actor: &mut Actor, endpoint: String, roles: &[Role]) -> Result<()> {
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
    companion
        .models
        .extend(roles.iter().map(|&role| w::ModelSelection {
            role: role.into(),
            connection_id: connection.id.clone(),
            model: if role == Role::QuickReply {
                QUICK_REPLY_MODEL.into()
            } else {
                "fixture".into()
            },
            ..Default::default()
        }));
    actor.put_companion(companion).await?;
    Ok(())
}

/// Registers the fixture device, grants its gesture, and activates the
/// companion on it, which is what puts a `body.*` capability in the prompt.
async fn activate_fixture_device(actor: &mut Actor) -> Result<()> {
    crate::device::connect(
        actor,
        "fixture-desktop",
        vec![
            w::Capability {
                name: "body.motion".into(),
                schema_json: r#"{"type":"object"}"#.into(),
                read_only: true,
                dialogue: true,
                ..Default::default()
            },
            w::Capability {
                name: "eye.sense".into(),
                schema_json: r#"{"type":"object"}"#.into(),
                sense: true,
                ..Default::default()
            },
        ],
    )
    .await?;
    crate::device::activate(
        actor,
        w::ActivationRequest {
            companion_id: "ene".into(),
            device_id: "fixture-desktop".into(),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// Boots the host on the scripted fixture, with `roles` on the companion and,
/// when `device` is set, an activated device that offers one gesture.
async fn fixture(script: Arc<Script>, roles: &[Role], device: bool) -> Result<Fixture> {
    let (server, base) = serve(scripted_chat(script)).await?;
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let endpoint = format!("{base}/v1");
    let roles = roles.to_vec();
    let events = host
        .call(move |actor| {
            Box::pin(async move {
                seed_two_stage(actor, endpoint, &roles).await?;
                if device {
                    activate_fixture_device(actor).await?;
                }
                Ok::<_, anyhow::Error>(actor.events.subscribe())
            })
        })
        .await?;
    Ok(Fixture {
        host,
        running,
        events,
        server,
        _root: root,
    })
}

/// Utters one spoken turn at the companion, as a committed transcript does when
/// one companion alone hears it.
async fn spoken_turn(host: &Host, text: &str) -> Result<()> {
    spoken_turn_with(host, text, None).await
}

/// Utters one spoken turn that opens with `draft`, when it was written for it.
async fn spoken_turn_with(
    host: &Host,
    text: &str,
    draft: Option<crate::chat::Draft>,
) -> Result<()> {
    let text = text.to_owned();
    host.call(move |actor| {
        Box::pin(async move {
            let companion = actor.companion("ene").await?;
            let trace = Arc::new(parking_lot::Mutex::new(
                crate::voice::latency::TurnTrace::new(),
            ));
            actor
                .send_group_with_trace(vec![companion], text, Some(trace), draft)
                .await?;
            Ok(())
        })
    })
    .await
}

/// One turn as the listener saw it.
struct Heard {
    deltas: Vec<w::TextDelta>,
    /// The text deltas that carried something, in the order they arrived.
    shown: Vec<String>,
    outcome: w::TurnState,
}

/// Reads the turn's events until it reaches its verdict.
async fn hear_out(events: &mut tokio::sync::broadcast::Receiver<w::Event>) -> Result<Heard> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut heard = Heard {
            deltas: Vec::new(),
            shown: Vec::new(),
            outcome: w::TurnState::default(),
        };
        loop {
            let event = events.recv().await?;
            match event.payload {
                Some(Payload::Delta(delta)) => {
                    if !delta.text.trim().is_empty() {
                        heard.shown.push(delta.text.clone());
                    }
                    heard.deltas.push(*delta);
                }
                // The turn announces that it is running before it streams;
                // only the verdict that follows ends the wait.
                Some(Payload::Turn(turn)) if turn.outcome != w::Outcome::Running => {
                    heard.outcome = *turn;
                    return Ok::<_, anyhow::Error>(heard);
                }
                _ => {}
            }
        }
    })
    .await?
}

/// The chat messages one fixture request carried, as `(role, content)`.
fn messages(asked: &Asked) -> Vec<(String, String)> {
    serde_json::from_str::<Vec<serde_json::Value>>(&asked.messages)
        .unwrap_or_default()
        .iter()
        .map(|message| {
            (
                message["role"].as_str().unwrap_or_default().to_owned(),
                message["content"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// The messages the fixture companion's journal holds, as `(role, text, turn)`.
async fn journal(host: &Host) -> Result<Vec<(String, String, String)>> {
    host.call(|actor| {
        let db = actor.db.clone();
        Box::pin(async move {
            Ok(sqlx::query_as(
                "SELECT role, text, turn_id FROM conversation_messages WHERE companion_id='ene' ORDER BY position",
            )
            .fetch_all(&db)
            .await?)
        })
    })
    .await
}

/// The assistant messages of one journal, as `(text, turn)`.
fn assistants(rows: &[(String, String, String)]) -> Vec<(String, String)> {
    rows.iter()
        .filter(|(role, ..)| role == "assistant")
        .map(|(_, text, turn)| (text.clone(), turn.clone()))
        .collect()
}

/// Drafts the quick reply for `text`, as a pause in the speaker's utterance
/// does.
async fn draft(host: &Host, text: &str) -> Result<crate::chat::Draft> {
    let companion = host
        .call(|actor| Box::pin(async move { actor.companion("ene").await }))
        .await?;
    crate::chat::start_draft(host, companion, text.to_owned()).await
}

/// Waits until the fixture has answered `count` requests.
async fn asked(script: &Script, count: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while script.asked.lock().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

/// Reads turns until one completes, past the ones a later input replaced.
async fn completed(events: &mut tokio::sync::broadcast::Receiver<w::Event>) -> Result<Heard> {
    loop {
        let heard = hear_out(events).await?;
        if heard.outcome.outcome == w::Outcome::Completed {
            return Ok(heard);
        }
    }
}

/// The user messages of one journal.
fn users(rows: &[(String, String, String)]) -> Vec<String> {
    rows.iter()
        .filter(|(role, ..)| role == "user")
        .map(|(_, text, _)| text.clone())
        .collect()
}

/// Waits until the companion has no turn left running.
async fn idle(host: &Host) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let active = host
                .call(|actor| Box::pin(async move { Ok(actor.active_turns().len()) }))
                .await?;
            if active == 0 {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn a_spoken_turn_answers_with_the_quick_reply_and_then_the_head() -> Result<()> {
    let script = Script::new(Answer::Now(QUICK_REPLY_REPLY), Answer::Now(HEAD_REPLY));
    let mut fixture = fixture(
        Arc::clone(&script),
        &[Role::Dialogue, Role::QuickReply],
        true,
    )
    .await?;
    spoken_turn(&fixture.host, "明日の天気を調べて").await?;
    let heard = hear_out(&mut fixture.events).await?;
    assert_eq!(heard.outcome.outcome, w::Outcome::Completed);
    let asked = script.asked.lock().clone();
    assert_eq!(
        asked.len(),
        2,
        "the turn asked {:?}",
        asked.iter().map(|asked| &asked.model).collect::<Vec<_>>()
    );
    assert_eq!(
        asked[0].model, QUICK_REPLY_MODEL,
        "the quick reply answers first"
    );
    assert_eq!(asked[1].model, "fixture", "then the head answers");
    // The device declares a gesture and an eye, and the quick reply may only
    // reach the gesture: every other capability is the head's.
    assert_eq!(
        asked[0].tools,
        [crate::tools::wire_name(&["device", "body.motion"])],
        "the quick reply was offered more than the device's body capabilities"
    );
    assert!(
        asked[1]
            .tools
            .iter()
            .any(|tool| *tool == crate::tools::wire_name(&["device", "body.motion"])),
        "the head lost the device's gesture: {:?}",
        asked[1].tools
    );
    for head_only in ["work", "schedule", "memory", "memory_search", "skill"] {
        assert!(
            !asked[0].tools.iter().any(|tool| tool == head_only),
            "the quick reply was offered {head_only}"
        );
        assert!(
            asked[1].tools.iter().any(|tool| tool == head_only),
            "the head was not offered {head_only}: {:?}",
            asked[1].tools
        );
    }
    // A capability the device does not address as `body.*` is no dialogue tool,
    // so no stage is offered the eye.
    assert!(
        asked
            .iter()
            .all(|asked| !asked.tools.iter().any(|tool| tool.contains("eye"))),
        "a capability outside body.* became a tool: {:?}",
        asked.iter().map(|asked| &asked.tools).collect::<Vec<_>>()
    );
    // The quick reply is told to answer at once, in the tail it shares with no
    // one.
    assert!(
        asked[0].messages.contains("これは即答です"),
        "the quick reply was not told to answer at once"
    );
    assert!(
        !asked[1].messages.contains("これは即答です"),
        "the head was told to answer at once"
    );
    // The head answers the input it just took in, and what it already said
    // follows that input in the same user message: the quick reply is not
    // replayed as a turn of the head's own history.
    let head = messages(&asked[1]);
    assert!(
        head.iter()
            .all(|(role, text)| role.as_str() != "assistant" || !text.contains(QUICK_REPLY_REPLY)),
        "the quick reply was replayed as a history message: {head:?}"
    );
    let (role, last) = head.last().context("the head request carried no message")?;
    assert_eq!(role.as_str(), "user", "the head's request ends with {last}");
    let input_at = last
        .find("明日の天気を調べて")
        .context("the latest input is missing from the head's prompt")?;
    let echo_at = last
        .find(QUICK_REPLY_ECHO)
        .context("the head was not shown what it already said")?;
    let quick_reply_at = last
        .find(QUICK_REPLY_REPLY)
        .context("the quick reply is missing from the head's prompt")?;
    let instruction_at = last
        .find("直前の自分の発言は即答です")
        .context("the head was not told the quick reply already spoke")?;
    assert!(
        input_at < echo_at && echo_at < quick_reply_at,
        "the quick reply did not follow the latest input: {last}"
    );
    assert!(
        quick_reply_at < instruction_at,
        "the instruction did not follow the quick reply: {last}"
    );
    // The quick reply is shown before the head.
    let quick_reply_at = heard
        .shown
        .iter()
        .position(|text| text.contains("わかった"))
        .context("the quick reply never streamed")?;
    let head_at = heard
        .shown
        .iter()
        .position(|text| text.contains("晴れ"))
        .context("the head never streamed")?;
    assert!(
        quick_reply_at < head_at,
        "the head answered before the quick reply: {:?}",
        heard.shown
    );
    // Both utterances are assistant messages of the one spoken turn.
    let rows = journal(&fixture.host).await?;
    let spoken = assistants(&rows);
    assert_eq!(spoken.len(), 2, "the turn persisted {spoken:?}");
    assert_eq!(spoken[0].0, QUICK_REPLY_REPLY);
    assert_eq!(spoken[1].0, HEAD_REPLY);
    assert_eq!(
        spoken[0].1, spoken[1].1,
        "the two utterances belong to different turns"
    );
    assert_eq!(
        spoken[0].1,
        rows.first().map_or_default(|(_, _, turn)| turn.clone()),
        "both utterances belong to the turn's own user message"
    );
    fixture.finish().await
}

#[tokio::test]
async fn a_quick_reply_that_misses_its_budget_leaves_the_head_to_answer_alone() -> Result<()> {
    let script = Script::new(
        Answer::Late(Duration::from_secs(6), QUICK_REPLY_REPLY),
        Answer::Now(HEAD_REPLY),
    );
    let mut fixture = fixture(
        Arc::clone(&script),
        &[Role::Dialogue, Role::QuickReply],
        false,
    )
    .await?;
    spoken_turn(&fixture.host, "明日の天気を調べて").await?;
    let heard = hear_out(&mut fixture.events).await?;
    assert_eq!(heard.outcome.outcome, w::Outcome::Completed);
    let arrived = script.arrived.lock().clone();
    assert_eq!(
        arrived.len(),
        2,
        "the head must answer even when the quick reply does not"
    );
    let waited = arrived[1].duration_since(arrived[0]);
    assert!(
        waited < Duration::from_secs(3),
        "the head waited {waited:?} for a quick reply that missed its 1.5 s budget"
    );
    // Nothing of the quick reply reached the journal.
    let rows = journal(&fixture.host).await?;
    assert_eq!(
        assistants(&rows).len(),
        1,
        "a discarded quick reply persists nothing: {rows:?}"
    );
    assert!(
        rows.iter().all(|(_, text, _)| !text.contains("わかった")),
        "the discarded quick reply was kept: {rows:?}"
    );
    fixture.finish().await
}

#[tokio::test]
async fn a_failing_quick_reply_still_leaves_the_head_to_answer() -> Result<()> {
    let script = Script::new(Answer::Fail, Answer::Now(HEAD_REPLY));
    let mut fixture = fixture(
        Arc::clone(&script),
        &[Role::Dialogue, Role::QuickReply],
        false,
    )
    .await?;
    spoken_turn(&fixture.host, "明日の天気を調べて").await?;
    let heard = hear_out(&mut fixture.events).await?;
    assert_eq!(
        heard.outcome.outcome,
        w::Outcome::Completed,
        "a quick reply that failed must not fail the turn"
    );
    assert_eq!(script.asked.lock().len(), 2, "the head answered after it");
    let rows = journal(&fixture.host).await?;
    let spoken = assistants(&rows);
    assert_eq!(
        spoken.len(),
        1,
        "the failed quick reply persists nothing: {rows:?}"
    );
    assert_eq!(spoken[0].0, HEAD_REPLY);
    assert!(
        !script.asked.lock()[1]
            .messages
            .contains("直前の自分の発言は即答です"),
        "the head was told a quick reply had spoken"
    );
    fixture.finish().await
}

#[tokio::test]
async fn a_silent_head_shows_nothing_and_keeps_only_the_quick_reply_message() -> Result<()> {
    let script = Script::new(Answer::Now(QUICK_REPLY_REPLY), Answer::Now("<silent/>"));
    let mut fixture = fixture(
        Arc::clone(&script),
        &[Role::Dialogue, Role::QuickReply],
        false,
    )
    .await?;
    spoken_turn(&fixture.host, "明日の天気を調べて").await?;
    let heard = hear_out(&mut fixture.events).await?;
    assert_eq!(heard.outcome.outcome, w::Outcome::Completed);
    assert_eq!(
        script.asked.lock().len(),
        2,
        "the head always answers, even to stay quiet"
    );
    assert!(
        heard.shown.iter().all(|text| !text.contains("silent")),
        "a silent head showed its own prefix: {:?}",
        heard.shown
    );
    let rows = journal(&fixture.host).await?;
    let spoken = assistants(&rows);
    assert_eq!(
        spoken.len(),
        1,
        "a silent head persists nothing of its own: {rows:?}"
    );
    assert_eq!(spoken[0].0, QUICK_REPLY_REPLY);
    fixture.finish().await
}

#[tokio::test]
async fn a_typed_message_answers_with_the_head_alone() -> Result<()> {
    let script = Script::new(Answer::Now(QUICK_REPLY_REPLY), Answer::Now(HEAD_REPLY));
    let mut fixture = fixture(
        Arc::clone(&script),
        &[Role::Dialogue, Role::QuickReply],
        false,
    )
    .await?;
    fixture
        .host
        .call(|actor| {
            Box::pin(actor.send(w::SendRequest {
                companion_id: "ene".into(),
                text: "明日の天気は？".into(),
                ..Default::default()
            }))
        })
        .await?;
    let heard = hear_out(&mut fixture.events).await?;
    assert_eq!(heard.outcome.outcome, w::Outcome::Completed);
    let asked = script.asked.lock().clone();
    assert_eq!(asked.len(), 1, "a typed message asks once");
    assert_eq!(asked[0].model, "fixture", "the head answered alone");
    assert!(!asked[0].messages.contains("これは即答です"));
    assert!(!asked[0].messages.contains("直前の自分の発言は即答です"));
    assert_eq!(assistants(&journal(&fixture.host).await?).len(), 1);
    fixture.finish().await
}

#[tokio::test]
async fn a_group_of_companions_never_opens_with_a_quick_reply() -> Result<()> {
    let script = Script::new(Answer::Now(QUICK_REPLY_REPLY), Answer::Now(HEAD_REPLY));
    let fixture = fixture(
        Arc::clone(&script),
        &[Role::Dialogue, Role::QuickReply],
        false,
    )
    .await?;
    // A second companion hears the same uttered turn.
    fixture
        .host
        .call(|actor| {
            Box::pin(async move {
                let mut second = actor.companion("ene").await?;
                second.id = "second".into();
                second.name = "セカンド".into();
                second.revision = 0;
                actor.put_companion(second).await?;
                Ok(())
            })
        })
        .await?;
    fixture
        .host
        .call(|actor| {
            Box::pin(async move {
                let first = actor.companion("ene").await?;
                let second = actor.companion("second").await?;
                let trace = Arc::new(parking_lot::Mutex::new(
                    crate::voice::latency::TurnTrace::new(),
                ));
                actor
                    .send_group_with_trace(
                        vec![first, second],
                        "みんな元気？".into(),
                        Some(trace),
                        None,
                    )
                    .await?;
                Ok(())
            })
        })
        .await?;
    idle(&fixture.host).await?;
    let models: Vec<String> = script
        .asked
        .lock()
        .iter()
        .map(|asked| asked.model.clone())
        .collect();
    assert!(
        !models.iter().any(|model| model == QUICK_REPLY_MODEL),
        "a group of companions opened with a quick reply: {models:?}"
    );
    assert!(
        models.iter().any(|model| model == "fixture"),
        "no head answered the group: {models:?}"
    );
    fixture.finish().await
}

#[tokio::test]
async fn a_companion_without_a_quick_reply_model_answers_with_the_head_alone() -> Result<()> {
    let script = Script::new(Answer::Now(QUICK_REPLY_REPLY), Answer::Now(HEAD_REPLY));
    let mut fixture = fixture(Arc::clone(&script), &[Role::Dialogue], false).await?;
    spoken_turn(&fixture.host, "明日の天気を調べて").await?;
    let heard = hear_out(&mut fixture.events).await?;
    assert_eq!(heard.outcome.outcome, w::Outcome::Completed);
    let asked = script.asked.lock().clone();
    assert_eq!(
        asked.len(),
        1,
        "a companion without a quick reply asks once"
    );
    assert_eq!(asked[0].model, "fixture");
    assert!(!asked[0].messages.contains("直前の自分の発言は即答です"));
    assert_eq!(assistants(&journal(&fixture.host).await?).len(), 1);
    fixture.finish().await
}

#[tokio::test]
async fn a_draft_writes_the_quick_reply_unseen_and_only_the_turn_for_its_words_opens_with_it()
-> Result<()> {
    let script = Script::new(Answer::Now(QUICK_REPLY_REPLY), Answer::Now(HEAD_REPLY));
    let mut fixture = fixture(
        Arc::clone(&script),
        &[Role::Dialogue, Role::QuickReply],
        false,
    )
    .await?;
    let written = draft(&fixture.host, "明日の天気を調べて").await?;
    asked(&script, 1).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Nothing of a draft is shown or kept before its turn exists.
    while let Ok(event) = fixture.events.try_recv() {
        assert!(
            !matches!(event.payload, Some(Payload::Delta(_) | Payload::Message(_))),
            "the draft reached the client: {event:?}"
        );
    }
    assert_eq!(
        journal(&fixture.host).await?.len(),
        0,
        "the draft was saved"
    );
    spoken_turn_with(&fixture.host, "明日の天気を調べて", Some(written)).await?;
    let heard = completed(&mut fixture.events).await?;
    let models: Vec<String> = script
        .asked
        .lock()
        .iter()
        .map(|asked| asked.model.clone())
        .collect();
    assert_eq!(
        models,
        [QUICK_REPLY_MODEL, "fixture"],
        "the turn asked the quick reply again instead of taking the draft"
    );
    assert!(
        heard.shown.iter().any(|text| text.contains("わかった")),
        "{:?}",
        heard.shown
    );
    let spoken = assistants(&journal(&fixture.host).await?);
    let texts: Vec<&str> = spoken.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(texts, [QUICK_REPLY_REPLY, HEAD_REPLY]);
    // A draft written for other words answers nothing: the turn asks afresh.
    let stale = draft(&fixture.host, "今日は雨だね").await?;
    asked(&script, 3).await?;
    spoken_turn_with(&fixture.host, "明日の天気を調べて", Some(stale)).await?;
    completed(&mut fixture.events).await?;
    let models: Vec<String> = script
        .asked
        .lock()
        .iter()
        .map(|asked| asked.model.clone())
        .collect();
    assert_eq!(
        models[3..],
        [QUICK_REPLY_MODEL, "fixture"],
        "a stale draft answered the turn"
    );
    fixture.finish().await
}

#[tokio::test]
async fn a_remark_made_before_the_answer_folds_into_the_input_nobody_answered_yet() -> Result<()> {
    let script = Script::new(
        Answer::Now(QUICK_REPLY_REPLY),
        Answer::Late(Duration::from_millis(600), HEAD_REPLY),
    );
    let mut fixture = fixture(Arc::clone(&script), &[Role::Dialogue], false).await?;
    spoken_turn(&fixture.host, "今日は雨だったんだよね").await?;
    asked(&script, 1).await?;
    spoken_turn(&fixture.host, "そして明日は晴れるって").await?;
    completed(&mut fixture.events).await?;
    let rows = journal(&fixture.host).await?;
    assert_eq!(
        users(&rows),
        ["今日は雨だったんだよね\nそして明日は晴れるって"],
        "the history kept the two halves apart"
    );
    assert_eq!(assistants(&rows).len(), 1, "both halves were answered");
    let last = script
        .asked
        .lock()
        .last()
        .cloned()
        .context("nothing was asked")?;
    let (_, input) = messages(&last)
        .pop()
        .context("the request carried nothing")?;
    assert!(
        input.contains("今日は雨") && input.contains("明日は晴れる"),
        "the answer was asked for half the input: {input}"
    );
    // An answered input stays as it was: what follows is a new one.
    spoken_turn(&fixture.host, "ありがとう").await?;
    completed(&mut fixture.events).await?;
    assert_eq!(users(&journal(&fixture.host).await?).len(), 2);
    fixture.finish().await
}

#[tokio::test]
async fn a_remark_after_the_turn_acted_is_a_new_input() -> Result<()> {
    let script = Script::new(
        Answer::Now(QUICK_REPLY_REPLY),
        Answer::Act(Duration::from_millis(600), HEAD_REPLY),
    );
    let mut fixture = fixture(Arc::clone(&script), &[Role::Dialogue], false).await?;
    spoken_turn(&fixture.host, "今日は雨だったんだよね").await?;
    // The second request carries the search's result: the turn has acted.
    asked(&script, 2).await?;
    spoken_turn(&fixture.host, "そして明日は晴れるって").await?;
    completed(&mut fixture.events).await?;
    assert_eq!(
        users(&journal(&fixture.host).await?),
        ["今日は雨だったんだよね", "そして明日は晴れるって"],
        "an input the turn had acted on was rewritten"
    );
    fixture.finish().await
}
