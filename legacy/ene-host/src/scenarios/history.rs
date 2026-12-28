//! What the prompt history shows of the calls a turn made.
//!
//! A call is kept beside the words, and the next turn that has its tool reads it
//! where it happened: a companion that only read its own words would learn to say
//! that it did something instead of doing it. Nobody else reads the calls.

use crate::{
    actor::{Actor, id, now},
    inbox, journal,
    testing::{
        Reply, Request, Scripted, TestActor, TestHost, column, gesture, lines, roles, waiting,
    },
    tools::wire_name,
};
use anyhow::{Context as _, Result};
use ene_core::{
    conversation::{Action, Message, Role as Speaker},
    event::Event,
    reflection,
};
use ene_rpc::{self as w, model_selection::Role};
use serde_json::json;

/// The input the fixture is asked to work on, and what the turn that starts the
/// work answers.
const REQUEST: &str = "ブラウザで明日の天気を調べて";
const INSTRUCTION: &str = "明日の天気をブラウザで調べる";
const STARTED: &str = "作業を走らせました。";
const NEXT: &str = "どうなった？";

/// The event a companion answers when the host, not the person, starts it.
const EVENT: &str = "[Touch] The person touched your hand.";

/// The capability the test device offers the dialogue.
const GESTURE: &str = "body.motion";

/// The call that starts the work the companion was asked for.
fn start_work() -> Reply {
    let start = json!({"action": "start", "instruction": INSTRUCTION});
    Reply::call("work", start)
}

/// The action the journal kept, which is the one message that is not words.
async fn kept_action(host: &TestHost) -> Result<Action> {
    let journal = host.journal().await?;
    let mut kept = journal.iter().filter(|message| message.role == "action");
    let action = kept.next().context("the call was not journalled")?;
    Ok(serde_json::from_str(&action.text)?)
}

/// Where among its messages a request carries a call to `work`.
fn work_call(request: &Request) -> Option<usize> {
    request.messages().iter().position(|message| {
        let mut calls = message["tool_calls"].as_array().into_iter().flatten();
        calls.any(|call| call["function"]["name"] == "work")
    })
}

/// A page of the history of `ene`, as a client reads it.
async fn page(actor: &Actor, before: u64, limit: u32) -> Result<w::History> {
    let request = w::HistoryRequest {
        companion_id: "ene".into(),
        before,
        limit,
        ..Default::default()
    };
    actor.history(request).await
}

#[tokio::test]
async fn a_call_a_turn_made_is_the_next_turns_history() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Dialogue,
        [
            start_work(),
            Reply::say(STARTED),
            Reply::say("まだ調べているところだよ。"),
        ],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let first = host.say(REQUEST).await?;
    let ended = host.watch().await?;
    assert_eq!(ended.turn.turn_id, first);
    assert_eq!(ended.turn.outcome, w::Outcome::Completed);

    // The turn kept the call it made, beside the words it said.
    let kept = host.journal().await?;
    assert_eq!(roles(&kept), ["user", "action", "assistant"]);
    let action = kept_action(&host).await?;
    assert_eq!(action.call, "call-1");
    assert_eq!(action.tool, "work");
    assert_eq!(action.arguments["action"], "start");
    assert_eq!(action.arguments["instruction"], INSTRUCTION);
    assert!(
        action.output.contains("session"),
        "what the call answered is kept: {}",
        action.output
    );

    let second = host.say(NEXT).await?;
    assert_eq!(host.watch().await?.turn.turn_id, second);

    // The next request shows the call, its result and the words that followed them
    // where they happened, and the input comes last.
    let request = models.last(Role::Dialogue)?;
    let place = work_call(&request).context("the call did not reach the next turn")?;
    let [called, result, said, ..] = &request.messages()[place..] else {
        anyhow::bail!("the history ends with the call")
    };
    let call = &called["tool_calls"][0];
    let arguments = call["function"]["arguments"].as_str().unwrap_or_default();
    assert!(arguments.contains(r#""action":"start""#), "{call}");
    assert_eq!(result["role"], "tool");
    assert_eq!(result["tool_call_id"], call["id"]);
    assert_eq!(result["content"], action.output);
    assert_eq!(said["content"], STARTED);
    assert!(request.input().contains(NEXT), "{}", request.input());
    Ok(())
}

#[tokio::test]
async fn a_turn_without_the_tool_carries_no_call_and_keeps_its_own_input() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Dialogue,
        [start_work(), Reply::say(STARTED), Reply::say("はい。")],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let first = host.say(REQUEST).await?;
    assert_eq!(host.watch().await?.turn.turn_id, first);

    // The host, not the person, starts the next turn, as a perception report
    // does.
    host.call(async |actor| actor.trigger("ene", EVENT.into()).await)
        .await?;
    assert_eq!(host.watch().await?.turn.outcome, w::Outcome::Completed);

    // The event turn was given no tool of its own, so the call the journal holds
    // stays out of its history.
    let request = models.last(Role::Dialogue)?;
    assert!(request.input().contains(EVENT), "{}", request.input());
    assert_eq!(work_call(&request), None, "{}", request.body);
    // What started the turn is what the journal keeps of it, not a placeholder.
    let journal = host.journal().await?;
    assert!(lines(&journal).contains(&("trigger", EVENT)), "{journal:?}");
    Ok(())
}

#[tokio::test]
async fn a_call_stays_out_of_what_a_client_and_the_reflection_read() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [start_work(), Reply::say(STARTED)]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let first = host.say(REQUEST).await?;
    assert_eq!(host.watch().await?.turn.turn_id, first);
    let shown = host.call(async |actor| page(actor, 0, 100).await).await?;
    let shown = shown.messages.iter().map(|message| message.text.as_str());
    assert!(
        shown.eq([REQUEST, STARTED]),
        "a client reads the words alone"
    );
    let read = host
        .call(async |actor| {
            let mut db = actor.db.acquire().await?;
            let entries = journal::unsummarized(&mut db, "ene", 100).await?;
            let messages = entries.into_iter().map(|entry| entry.message).collect();
            Ok(reflection::batches(messages, 100_000).concat())
        })
        .await?;
    let read = read.iter().map(|message| message.text.as_str());
    assert!(read.eq([REQUEST, STARTED]), "so does the reflection");
    Ok(())
}

/// The remark a turn makes before it calls a tool, and what it answers with.
const REMARK: &str = "まずは手を振ります。";
const ANSWER: &str = "手を振りました。";

/// What a companion said before a call is in the history before the call runs:
/// the device is answered only once the test has read the remark, and the turn
/// reads what the companion said, then what it did, then what it answered.
#[tokio::test]
async fn the_remark_before_a_call_is_kept_before_the_call_runs() -> Result<()> {
    let models = Scripted::start().await?;
    let wave = wire_name(&["device", GESTURE]);
    let remark = Reply::say_then_call(REMARK, &wave, json!({}));
    models.answer(Role::Dialogue, [remark, Reply::say(ANSWER)]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let mut device = host.device(vec![gesture()]).await?;
    let first = host.say(REQUEST).await?;
    let operation = device.offered().await?;
    let kept = host.journal().await?;
    assert_eq!(
        lines(&kept),
        [("user", REQUEST), ("assistant", REMARK)],
        "the remark reached the history only after the call it introduces"
    );
    device.finish(&operation, "{}").await?;
    let ended = host.watch().await?;
    assert_eq!(ended.turn.turn_id, first);
    assert_eq!(ended.turn.outcome, w::Outcome::Completed);
    let kept = host.journal().await?;
    assert_eq!(
        roles(&kept),
        ["user", "assistant", "action", "assistant"],
        "the turn read out of order"
    );
    assert_eq!(kept[1].text, REMARK);
    assert_eq!(kept[3].text, ANSWER);
    // The call is the one the turn made, with what the device answered.
    let action = kept_action(&host).await?;
    assert_eq!(action.tool, wave);
    assert_eq!(action.output, "{}");
    Ok(())
}

/// Starts the turn of one scheduled request, and answers the id it answers by.
async fn scheduled(host: &TestHost) -> Result<String> {
    host.call(async |actor| {
        let due = Event::ScheduleDue {
            instruction: INSTRUCTION.into(),
        };
        let turn = waiting(actor, "evening", due).await?;
        inbox::deliver(actor).await?;
        Ok(turn)
    })
    .await
}

/// A scheduled turn that calls `work` and then answers reads as it happened: the
/// request it answers, then the call, then the answer.
#[tokio::test]
async fn a_scheduled_turn_keeps_its_request_before_what_it_did() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [start_work(), Reply::say(STARTED)]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let turn = scheduled(&host).await?;
    let ended = host.watch().await?;
    assert_eq!(ended.turn.turn_id, turn);
    assert_eq!(ended.turn.outcome, w::Outcome::Completed);
    let kept = host.journal().await?;
    assert_eq!(
        roles(&kept),
        ["trigger", "action", "assistant"],
        "the turn read out of order"
    );
    assert_eq!(
        kept[0].text,
        format!("[Scheduled request] {INSTRUCTION}"),
        "the request the turn answered is what it kept first"
    );
    assert_eq!(kept[2].text, STARTED);
    Ok(())
}

/// A turn on an inbox entry that failed after a call is attempted again on the
/// same entry: the request it answers is written once, not once per attempt.
#[tokio::test]
async fn a_second_attempt_at_an_inbox_entry_writes_its_request_once() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Dialogue,
        [
            // A start without what it needs is refused, and the entry stays.
            Reply::call("work", json!({"action": "start"})),
            Reply::refuse(),
            Reply::say(STARTED),
        ],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let turn = scheduled(&host).await?;
    let failed = host.watch().await?;
    assert_eq!(failed.turn.turn_id, turn);
    assert_eq!(failed.turn.outcome, w::Outcome::Failed);
    let kept = host.journal().await?;
    assert_eq!(roles(&kept), ["trigger", "action"], "the first attempt");

    // The entry waits for another attempt, which starts the same turn again.
    host.retry_waiting().await?;
    let completed = host.watch().await?;
    assert_eq!(
        completed.turn.turn_id, turn,
        "the attempt answers the same entry"
    );
    assert_eq!(completed.turn.outcome, w::Outcome::Completed);
    let kept = host.journal().await?;
    assert_eq!(
        roles(&kept),
        ["trigger", "action", "assistant"],
        "the request was written once per attempt"
    );
    assert_eq!(kept[2].text, STARTED);
    Ok(())
}

/// Keeps `count` messages in the journal, each its own turn, and folds the first
/// `folded` of them.
async fn seed(actor: &Actor, count: usize, folded: u64) -> Result<()> {
    let mut db = actor.db.acquire().await?;
    for index in 1..=count {
        let message = Message {
            id: format!("msg-{index}"),
            turn_id: format!("turn-{index}"),
            role: Speaker::User,
            text: format!("entry {index}"),
            time: 0,
        };
        journal::append(&mut db, "ene", &message, None).await?;
    }
    let summary = journal::Summary {
        through: folded,
        text: "summary".into(),
    };
    journal::summarize(&mut db, "ene", &summary).await
}

/// A client pages back from the newest message to the first, past the place up to
/// which the host folded what it reads itself.
#[tokio::test]
async fn history_pages_go_back_past_what_was_folded() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    seed(actor, 150, 130).await?;
    let mut before = 0;
    for (limit, first, last, next) in [
        (70, 81, 150, 81),
        (30, 51, 80, 51),
        (40, 11, 50, 11),
        (40, 1, 10, 0),
    ] {
        let page = page(actor, before, limit).await?;
        let shown = page.messages.iter().map(|message| message.position);
        assert!(shown.eq(first..=last), "{limit} before {before}");
        for message in &page.messages {
            assert_eq!(message.text, format!("entry {}", message.position));
        }
        assert_eq!(page.next_before, next);
        before = next;
    }
    Ok(())
}

/// A client that never heard back sends the same message again, long after the
/// host folded it.
#[tokio::test]
async fn a_message_sent_again_after_it_was_folded_is_taken_once() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let request = w::SendRequest {
        companion_id: "ene".into(),
        text: "old request".into(),
        message_id: "draft-1".into(),
        ..Default::default()
    };
    // It is journalled here directly: this host has no dialogue model, so a send
    // would fail and take its own message back.
    let turn = id();
    let message = Message {
        id: turn.clone(),
        turn_id: turn.clone(),
        role: Speaker::User,
        text: request.text.clone(),
        time: now(),
    };
    let message_id = Some(request.message_id.clone());
    actor.append_message("ene", message, message_id).await?;
    seed(actor, 130, 131).await?;
    assert_eq!(actor.send(request).await?.id, turn);
    let kept = "SELECT count(*) FROM conversation_messages";
    assert_eq!(column::<i64>(&actor.db, kept).await?, [131]);
    Ok(())
}
