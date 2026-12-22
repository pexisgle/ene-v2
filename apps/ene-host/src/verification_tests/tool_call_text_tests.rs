//! The turn a model ends with its tool call written out as words.
//!
//! The work model of the run this covers (deepseek-v4.1-flash, through an
//! OpenAI-compatible gateway) ended a work turn with the call it meant as text,
//! which the host kept as the run's report. These tests script that answer and
//! read what the host made of it: the turn is asked for the call again, and the
//! markup itself reaches nobody.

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

/// `text` with `|` for each fullwidth bar and `^` for the separator a
/// tokenizer writes between the words of a token: neither is
/// distinguishable in a source file.
fn written(text: &str) -> String {
    text.replace('|', "\u{FF5C}").replace('^', "\u{2581}")
}

/// The fullwidth bar the leak is written with, which a report never carries.
const BAR: char = '\u{FF5C}';

/// The answer the model of the run wrote instead of calling the tool: two
/// bars on each side of the name, no separator, and a space before each tag.
fn leaked_call() -> String {
    written(concat!(
        "<||DSML|| calls>\n",
        "<||DSML|| invoke name=\"device__plugin_computer-use_get_window_state\">\n",
        "<||DSML|| parameter name=\"pid\" string=\"false\">28444</||DSML|| parameter>\n",
        "</||DSML|| invoke>\n",
        "</||DSML|| calls>",
    ))
}

/// A model answering a script: one text per request, then the last one for
/// every request after them.
struct Script {
    answers: Vec<String>,
    asked: AtomicUsize,
    /// What each request asked, as the model read it.
    requests: parking_lot::Mutex<Vec<String>>,
}

impl Script {
    fn new(answers: &[String]) -> Arc<Self> {
        Arc::new(Self {
            answers: answers.to_vec(),
            asked: AtomicUsize::new(0),
            requests: parking_lot::Mutex::new(Vec::new()),
        })
    }

    /// The text this request is answered with.
    fn text(&self) -> String {
        let index = self.asked.fetch_add(1, Ordering::SeqCst);
        self.answers[index.min(self.answers.len() - 1)].clone()
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().clone()
    }
}

/// One answer as the event stream a streaming turn reads.
fn streamed(text: &str) -> String {
    let event = |delta: Value, finish: Option<&str>| {
        json!({
            "id": "fixture",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "fixture",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        })
    };
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        event(json!({"role": "assistant", "content": text}), None),
        event(json!({}), Some("stop")),
    )
}

fn scripted_chat(script: Arc<Script>) -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| {
            let script = Arc::clone(&script);
            async move {
                script.requests.lock().push(request.to_string());
                let text = script.text();
                if request["stream"] == true {
                    return ([("content-type", "text/event-stream")], streamed(&text))
                        .into_response();
                }
                Json(json!({
                    "id": "fixture",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "fixture",
                    "choices": [{
                        "index": 0,
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": text},
                    }],
                }))
                .into_response()
            }
        }),
    )
}

/// A host answering through the scripted fixture.
struct Fixture {
    host: Host,
    running: tokio::task::JoinHandle<()>,
    events: tokio::sync::broadcast::Receiver<w::Event>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    _root: tempfile::TempDir,
}

impl Fixture {
    /// The fixture host, with `roles` of the companion pointing at the
    /// scripted server.
    async fn start(script: Arc<Script>, roles: &[Role]) -> Result<Self> {
        let (server, base) = serve(scripted_chat(script)).await?;
        let root = tempfile::tempdir()?;
        let (host, running) = start(root.path()).await?;
        let endpoint = format!("{base}/v1");
        let roles = roles.to_vec();
        let events = host
            .call(move |actor| {
                Box::pin(async move {
                    seed_models(actor, endpoint, &roles, None).await?;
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
}

/// Starts the work `instruction` on a companion whose work model is the
/// scripted fixture, and answers the session and the run it queued.
async fn run_work(script: Arc<Script>, instruction: &str) -> Result<(Fixture, String, String)> {
    let fixture = Fixture::start(script, &[Role::Work]).await?;
    let receipt = fixture
        .host
        .call({
            let instruction = instruction.to_owned();
            |actor| {
                Box::pin(async move {
                    actor
                        .submit_work(
                            w::WorkInput {
                                companion_id: "ene".into(),
                                instruction,
                                ..Default::default()
                            },
                            None,
                        )
                        .await
                })
            }
        })
        .await?;
    Ok((fixture, receipt.session_id, receipt.id))
}

/// The run as it was stored once it ended: its outcome and its report.
async fn ended_run(host: &Host, session: &str, run: &str) -> Result<w::Run> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let session = session.to_owned();
            let runs = host
                .call(move |actor| {
                    Box::pin(async move {
                        let mut db = actor.db.acquire().await?;
                        let stored: w::WorkSession = crate::store::get(&mut db, "work", &session)
                            .await?
                            .context("the work session was not stored")?;
                        Ok::<_, anyhow::Error>(stored.runs)
                    })
                })
                .await?;
            if let Some(ended) = runs.into_iter().find(|stored| stored.id == run)
                && ended.outcome != w::Outcome::Running
                && ended.outcome != w::Outcome::Unspecified
            {
                return Ok::<_, anyhow::Error>(ended);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

/// A call the work model wrote as words is not the end of the work: the turn
/// is asked for the call through the tool interface, and the answer it gives
/// then is the one kept.
#[tokio::test]
async fn a_work_call_written_as_text_is_asked_for_again_and_the_later_answer_is_used() -> Result<()>
{
    let script = Script::new(&[leaked_call(), "ホットキーを押しました。".into()]);
    let (fixture, session, run) = run_work(script.clone(), "press ctrl+n").await?;
    let ended = ended_run(&fixture.host, &session, &run).await?;
    assert_eq!(ended.outcome, w::Outcome::Completed);
    assert_eq!(ended.report, "ホットキーを押しました。");
    assert!(!ended.report.contains(BAR));
    // The call came back as words, so the turn ran a second round carrying the
    // note, and nothing else of the leak.
    assert_eq!(script.asked.load(Ordering::SeqCst), 2);
    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].contains("Call the tool through the tool interface"),
        "the corrective note reached the model: {}",
        requests[1]
    );
    assert!(
        !requests[1].contains(BAR),
        "the leaked markup was handed back to the model: {}",
        requests[1]
    );
    fixture.finish().await?;
    Ok(())
}

/// A model that writes its call as words twice has nothing left to ask: the
/// run ends with a failure of its own, and its report says what to change,
/// without a character of the markup.
#[tokio::test]
async fn a_second_call_written_as_text_ends_the_run_with_its_own_report() -> Result<()> {
    let leaked = leaked_call();
    let script = Script::new(&[leaked.clone(), leaked]);
    let (fixture, session, run) = run_work(script.clone(), "press ctrl+n").await?;
    let ended = ended_run(&fixture.host, &session, &run).await?;
    assert_eq!(ended.outcome, w::Outcome::Failed);
    assert!(
        ended
            .report
            .contains("作業モデルが操作の指示を正しい形式で出せなかった"),
        "{}",
        ended.report
    );
    assert!(
        ended.report.contains("別のモデルを作業に割り当てる"),
        "the report says what to change: {}",
        ended.report
    );
    assert!(!ended.report.contains(BAR), "{}", ended.report);
    assert_eq!(script.asked.load(Ordering::SeqCst), 2);
    fixture.finish().await?;
    Ok(())
}

/// What the client shows of one turn: a delta that resets clears it, and the
/// texts that follow are the answer.
struct Shown {
    text: String,
    outcome: w::TurnState,
    replied: Option<String>,
}

/// Reads one dialogue turn as the person watched it.
async fn shown_turn(events: &mut tokio::sync::broadcast::Receiver<w::Event>) -> Result<Shown> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut shown = Shown {
            text: String::new(),
            outcome: w::TurnState::default(),
            replied: None,
        };
        loop {
            match events.recv().await?.payload {
                Some(Payload::Delta(delta)) => {
                    if delta.reset {
                        shown.text.clear();
                    } else {
                        shown.text.push_str(&delta.text);
                    }
                }
                Some(Payload::Message(message)) if message.role == w::message::Role::Assistant => {
                    shown.replied = Some(message.text);
                }
                Some(Payload::Turn(turn)) if turn.outcome != w::Outcome::Running => {
                    shown.outcome = *turn;
                    return Ok::<_, anyhow::Error>(shown);
                }
                _ => {}
            }
        }
    })
    .await?
}

/// A dialogue reply that writes its call as words is cleared from what the
/// person sees, and the round that follows is the answer they read and hear.
#[tokio::test]
async fn a_dialogue_reply_written_as_text_is_replaced_by_the_answer_that_follows() -> Result<()> {
    let script = Script::new(&[leaked_call(), "新しいタブを開きました。".into()]);
    let fixture = Fixture::start(script.clone(), &[Role::Dialogue]).await?;
    fixture
        .host
        .call(|actor| {
            Box::pin(actor.send(w::SendRequest {
                companion_id: "ene".into(),
                text: "新しいタブを開いて".into(),
                ..Default::default()
            }))
        })
        .await?;
    let mut events = fixture.events.resubscribe();
    let shown = shown_turn(&mut events).await?;
    assert_eq!(shown.outcome.outcome, w::Outcome::Completed);
    assert_eq!(shown.replied.as_deref(), Some("新しいタブを開きました。"));
    assert_eq!(
        shown.text, "新しいタブを開きました。",
        "the leak was retracted before the answer arrived"
    );
    assert!(!shown.text.contains(BAR));
    // The reply kept in the journal is the answer, never the markup.
    let journal = fixture
        .host
        .call(|actor| {
            let db = actor.db.clone();
            Box::pin(async move {
                let texts: Vec<String> = sqlx::query_scalar(
                    "SELECT text FROM conversation_messages WHERE companion_id = 'ene'",
                )
                .fetch_all(&db)
                .await?;
                Ok::<_, anyhow::Error>(texts)
            })
        })
        .await?;
    assert!(
        journal.iter().all(|text| !text.contains(BAR)),
        "the markup reached the journal: {journal:?}"
    );
    assert_eq!(script.asked.load(Ordering::SeqCst), 2);
    fixture.finish().await?;
    Ok(())
}
