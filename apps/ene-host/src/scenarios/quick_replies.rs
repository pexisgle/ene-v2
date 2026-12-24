//! The two-stage spoken turn: a quick reply answers at once, then the head
//! answers what the companion just said.
//!
//! Every test here drives the turn the microphone path drives - one companion
//! hearing a transcript - and reads the two model requests the scripted server
//! recorded, the text the person was shown and the messages the journal kept.

use crate::{
    chat::Draft,
    testing::{Reply, Scripted, TestHost, add_companion, eye, gesture, holds, lines},
    tools::wire_name,
    voice::latency::TurnClock,
};
use anyhow::Result;
use ene_rpc::{self as w, event::Payload, model_selection::Role};
use std::time::Duration;

/// What the quick reply and the head answer in the common fixture.
const QUICK_REPLY: &str = "わかった、見てみるね。";
const HEAD_REPLY: &str = "調べたところ、明日は晴れのようです。";

/// What a quick reply is told, and what a head whose quick reply spoke is told of
/// it.
const TOLD_QUICK: &str = "これは即答です";
const TOLD_HEAD: &str = "直前の自分の発言は即答です";

/// What the person said first.
const FIRST: &str = "明日の天気を調べて";

/// A host with both stages, whose head says [`HEAD_REPLY`] and whose quick reply is
/// `quick`, with the fixture voice on `ene`.
async fn stage(quick: Reply) -> Result<(Scripted, TestHost)> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::say(HEAD_REPLY)]);
    models.answer(Role::QuickReply, [quick]);
    let host = TestHost::with(&models, &[Role::Dialogue, Role::QuickReply]).await?;
    host.speak_as("ene").await?;
    Ok((models, host))
}

/// Drafts the quick reply for `text`, as a pause in the speaker's utterance does.
async fn draft(host: &TestHost, text: &str) -> Result<Draft> {
    Draft::of(&host.host, "ene", text.to_owned()).await
}

/// The head answers the input it just took in, and what it already said follows
/// that input in the same message: the quick reply is no turn of its history.
#[tokio::test]
async fn a_spoken_turn_answers_with_the_quick_reply_and_then_the_head() -> Result<()> {
    let (models, mut host) = stage(Reply::say(QUICK_REPLY)).await?;
    host.utter(FIRST, None).await?;
    let watched = host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    assert!(watched.showing("わかった")? < watched.showing("晴れ")?);
    let quick = &models.asked(Role::QuickReply)[..];
    let head = &models.asked(Role::Dialogue)[..];
    let ([quick], [head]) = (quick, head) else {
        anyhow::bail!("each stage answers once")
    };
    assert!(quick.at <= head.at, "the head was asked first");
    assert!(quick.body.to_string().contains(TOLD_QUICK));
    assert!(!head.body.to_string().contains(TOLD_QUICK));
    let mut history = head.messages().iter();
    assert!(history.all(|message| message["role"] != "assistant"));
    let input = head.input();
    let places = [FIRST, QUICK_REPLY, TOLD_HEAD].map(|words| input.find(words));
    assert!(places.iter().all(Option::is_some), "{input}");
    assert!(places.is_sorted(), "{input}");
    // Both utterances belong to the one spoken turn.
    let kept = host.journal().await?;
    assert_eq!(
        lines(&kept),
        [
            ("user", FIRST),
            ("assistant", QUICK_REPLY),
            ("assistant", HEAD_REPLY)
        ]
    );
    assert!(kept.iter().all(|message| message.turn == kept[0].turn));
    Ok(())
}

/// The quick reply may only move the companion's body: every tool that takes a
/// while or changes something is the head's.
#[tokio::test]
async fn a_quick_reply_is_offered_the_body_alone() -> Result<()> {
    let (models, mut host) = stage(Reply::say(QUICK_REPLY)).await?;
    host.device(vec![gesture(), eye()]).await?;
    host.utter(FIRST, None).await?;
    host.watch().await?;
    let body = wire_name(&["device", "body.motion"]);
    assert_eq!(models.last(Role::QuickReply)?.tools(), [body.as_str()]);
    let head = models.last(Role::Dialogue)?;
    let offered = head.tools();
    for tool in [
        &body,
        "work",
        "schedule",
        "memory",
        "memory_search",
        "skill",
    ] {
        assert!(offered.contains(&tool), "{tool}: {offered:?}");
    }
    // What the device does not address as `body.*` is no dialogue tool.
    assert!(!offered.iter().any(|tool| tool.contains("eye")));
    Ok(())
}

/// A quick reply that fails, or that is not there in time, costs the turn nothing:
/// the head answers alone and is told of no other words.
#[tokio::test]
async fn a_quick_reply_that_does_not_come_leaves_the_head_to_answer_alone() -> Result<()> {
    let late = Reply::say(QUICK_REPLY).after(Duration::from_secs(6));
    for quick in [late, Reply::refuse()] {
        let (models, mut host) = stage(quick).await?;
        host.utter(FIRST, None).await?;
        let watched = host.watch().await?;
        assert_eq!(watched.turn.outcome, w::Outcome::Completed);
        let prompt = models.last(Role::Dialogue)?.body.to_string();
        assert!(!prompt.contains(TOLD_HEAD), "{prompt}");
        assert_eq!(
            lines(&host.journal().await?),
            [("user", FIRST), ("assistant", HEAD_REPLY)]
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_silent_head_leaves_the_quick_reply_as_the_answer() -> Result<()> {
    let (models, mut host) = stage(Reply::say(QUICK_REPLY)).await?;
    models.answer(Role::Dialogue, [Reply::say("<silent/>")]);
    host.utter(FIRST, None).await?;
    let watched = host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    assert_eq!(models.asked(Role::Dialogue).len(), 1);
    assert!(watched.showing("silent").is_err(), "{}", watched.text);
    assert_eq!(
        lines(&host.journal().await?),
        [("user", FIRST), ("assistant", QUICK_REPLY)]
    );
    Ok(())
}

/// What a person types is read, so nothing has to be said at once.
#[tokio::test]
async fn a_typed_turn_opens_with_no_quick_reply() -> Result<()> {
    let (models, mut host) = stage(Reply::say(QUICK_REPLY)).await?;
    host.say(FIRST).await?;
    assert_eq!(host.watch().await?.kept(), [HEAD_REPLY]);
    assert!(models.asked(Role::QuickReply).is_empty());
    let prompt = models.last(Role::Dialogue)?.body.to_string();
    assert!(!prompt.contains(TOLD_QUICK) && !prompt.contains(TOLD_HEAD));
    Ok(())
}

/// Several companions who all said something at once would talk over each other.
#[tokio::test]
async fn a_group_of_companions_never_opens_with_a_quick_reply() -> Result<()> {
    let (models, host) = stage(Reply::say(QUICK_REPLY)).await?;
    host.call(async |actor| {
        let group = [
            actor.companion("ene").await?,
            add_companion(actor, "ken").await?,
        ];
        let clock = TurnClock::start();
        actor.send_group(&group, FIRST.into(), clock, None).await
    })
    .await?;
    holds(async || {
        host.call(async |actor| Ok(actor.active_turns().is_empty()))
            .await
    })
    .await?;
    assert!(models.asked(Role::QuickReply).is_empty());
    assert!(!models.asked(Role::Dialogue).is_empty(), "nobody answered");
    Ok(())
}

/// A pause drafts the quick reply before there is a turn to say it in. Nothing of
/// the draft is shown or kept until the turn for its words opens with it, and a
/// turn for other words asks afresh.
#[tokio::test]
async fn a_draft_is_said_by_the_turn_for_its_words_alone() -> Result<()> {
    let (models, mut host) = stage(Reply::say(QUICK_REPLY)).await?;
    let written = draft(&host, FIRST).await?;
    models.until_asked(Role::QuickReply, 1).await?;
    holds(async || Ok(models.last(Role::QuickReply)?.answered().is_some())).await?;
    while let Ok(event) = host.events.try_recv() {
        let shown = matches!(event.payload, Some(Payload::Delta(_) | Payload::Message(_)));
        assert!(!shown, "the draft reached the client: {event:?}");
    }
    assert!(host.journal().await?.is_empty(), "the draft was kept");
    host.utter(FIRST, Some(written)).await?;
    assert_eq!(host.watch().await?.kept(), [QUICK_REPLY, HEAD_REPLY]);
    assert_eq!(
        models.asked(Role::QuickReply).len(),
        1,
        "it was asked again"
    );

    let stale = draft(&host, "今日は雨だね").await?;
    models.until_asked(Role::QuickReply, 2).await?;
    host.utter(FIRST, Some(stale)).await?;
    assert_eq!(host.watch().await?.kept(), [QUICK_REPLY, HEAD_REPLY]);
    assert_eq!(
        models.asked(Role::QuickReply).len(),
        3,
        "it said a stale draft"
    );
    Ok(())
}
