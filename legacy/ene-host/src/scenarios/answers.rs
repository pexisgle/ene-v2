//! What a turn answers with, and what the person sees of it.
//!
//! Everything about the words a companion says: what a streamed answer shows,
//! what a silent one shows instead, and what the journal keeps of either.

use crate::{
    device::perception::perception,
    memory,
    testing::{
        DEVICE, Reply, Scripted, TestActor, TestHost, answers, choose, eye, holds, remember, roles,
        turn,
    },
};
use anyhow::Result;
use ene_rpc::{self as w, event::Payload, model_selection::Role, text_delta::Change};

/// What the person's message says.
const REQUEST: &str = "今日はどんな日？";

/// The fact that must reach the prompt and never the journal.
const PINNED: &str = "pinned memory for this prompt only";

/// A typed turn may be answered with silence, whether or not it calls a tool
/// first: nothing is shown, and of what it did only the call is kept.
#[tokio::test]
async fn a_typed_turn_answered_with_silence_shows_and_keeps_nothing() -> Result<()> {
    let search = Reply::call("memory_search", serde_json::json!({"query": "今日"}));
    let silence = Reply::say("<silent/>");
    for (replies, kept) in [
        (vec![silence.clone()], &["user"][..]),
        (vec![search, silence], &["user", "action"][..]),
    ] {
        let models = Scripted::start().await?;
        models.answer(Role::Dialogue, replies);
        let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
        let asked = host.say(REQUEST).await?;
        let watched = host.watch().await?;
        assert_eq!(watched.turn.turn_id, asked);
        assert_eq!(watched.turn.outcome, w::Outcome::Completed);
        assert!(watched.showing("").is_err(), "a silence was shown");
        assert_eq!(roles(&host.journal().await?), kept);
    }
    Ok(())
}

/// What the host tells the model beside the person's words is written for this
/// one request: the history keeps none of it.
#[tokio::test]
async fn what_a_prompt_adds_to_the_words_stays_out_of_the_journal() -> Result<()> {
    const ANSWER: &str = "The streamed companion reply";
    const SEEN: &str = "foreground fixture only";
    const MEANT: &str = "fixture interpretation";
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::say(ANSWER)]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    host.device(vec![eye()]).await?;
    host.call(async |actor| {
        let seen = w::Perception {
            observation: SEEN.into(),
            interpretation: MEANT.into(),
            ..Default::default()
        };
        perception(actor, DEVICE, seen).await?;
        memory::change(actor, remember(PINNED, 10)).await
    })
    .await?;
    // The report travels on its own, so the turn starts once the host read it.
    holds(async || seen(&host).await).await?;
    host.say(REQUEST).await?;
    let watched = host.watch().await?;
    assert_eq!(watched.kept(), [ANSWER]);
    assert_eq!(watched.text, ANSWER);
    let prompt = models.last(Role::Dialogue)?.body.to_string();
    let journal = host.journal().await?;
    for added in [PINNED, "[Current context]", SEEN, MEANT] {
        assert!(prompt.contains(added), "{added}: {prompt}");
        let mut kept = journal.iter();
        assert!(!kept.any(|message| message.text.contains(added)), "{added}");
    }
    // A report with nothing to say leaves the host without a report.
    host.call(async |actor| perception(actor, DEVICE, w::Perception::default()).await)
        .await?;
    assert!(!seen(&host).await?);
    Ok(())
}

/// Whether the host holds what the test device saw.
async fn seen(host: &TestHost) -> Result<bool> {
    host.call(async |actor| {
        let report = actor.observations.get(DEVICE);
        Ok(report.is_some_and(|report| report.seen.is_some()))
    })
    .await
}

/// An effort nobody chose is not sent, and a chosen one reaches the provider
/// beside the key that names the conversation.
#[tokio::test]
async fn the_dialogue_request_carries_its_tools_and_the_chosen_effort() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::say("こんにちは。")]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    host.say("Hello").await?;
    host.watch().await?;
    let first = models.last(Role::Dialogue)?;
    let offered = first.tools();
    for expected in ["work", "schedule", "memory", "skill"] {
        assert!(offered.contains(&expected), "{expected}: {offered:?}");
    }
    assert_eq!(first.body.get("reasoning_effort"), None);
    host.call(async |actor| {
        let high = answers(&[("reasoning_effort", "high")]);
        choose(actor, Role::Dialogue, |model| model.settings = high).await
    })
    .await?;
    host.say("Hello again").await?;
    host.watch().await?;
    let second = models.last(Role::Dialogue)?;
    assert_eq!(second.body["reasoning_effort"], "high", "{}", second.body);
    assert_eq!(second.body["prompt_cache_key"], "ene:dialogue");
    Ok(())
}

#[tokio::test]
async fn reconnect_snapshots_the_active_reply_before_resuming_live_deltas() -> Result<()> {
    let mut actor = TestActor::new().await?;
    let (_, mut first) = actor.subscribe().await?;
    turn(&mut actor, "ene", "reply");
    let dialogue = actor.conversations.turns["ene"].dialogue.clone();
    actor.show(&dialogue, Change::Text("first".into()));
    let said = |event: w::Event| match event.payload {
        Some(Payload::Delta(delta)) => delta.change,
        _ => None,
    };
    assert_eq!(said(first.try_recv()?), Some(Change::Text("first".into())));
    drop(first);
    actor.show(&dialogue, Change::Cleared(Box::default()));
    actor.show(&dialogue, Change::Text("while offline".into()));

    let ([event, _], mut reconnected) = actor.subscribe().await?;
    let Some(Payload::Snapshot(snapshot)) = &event.payload else {
        anyhow::bail!("expected an initial snapshot")
    };
    assert_eq!(
        snapshot.active_turns,
        [w::ActiveTurn {
            companion_id: "ene".into(),
            turn_id: "reply".into(),
            partial_text: "while offline".into(),
            ..Default::default()
        }]
    );
    actor.show(&dialogue, Change::Text(" after reconnect".into()));
    assert_eq!(
        said(reconnected.try_recv()?),
        Some(Change::Text(" after reconnect".into()))
    );
    actor.cancel_turn("ene").await;
    assert_eq!(actor.snapshot().await?.active_turns, []);
    Ok(())
}
