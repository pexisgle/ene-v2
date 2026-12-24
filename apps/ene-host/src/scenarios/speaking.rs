//! What the companion says, and how it reaches the device that plays it.
//!
//! A turn answers words, the words become sentences, and the engine turns them
//! into audio the device hears.

use crate::testing::{
    Reply, Request, Scripted, TestVoice, audible, gesture, holds, lines, played, roles, waiting,
};
use anyhow::Result;
use ene_core::event::Event;
use ene_rpc::{self as w, model_selection::Role};
use std::time::Duration;

const SENTENCES: [&str; 3] = [
    "これは一つ目のずいぶん長いセンテンスで、まだまだ続きます。",
    "これは二つ目のずいぶん長いセンテンスで、こちらも続きます。",
    "これは三つ目のずいぶん長いセンテンスで、ここで終わります。",
];

/// Three sentences written slowly enough that the first is heard while the model
/// still writes the rest.
fn a_long_reply() -> Reply {
    Reply::say(SENTENCES.concat()).paced(Duration::from_millis(250))
}

/// What the engine was asked to say so far, in order.
fn spoken(models: &Scripted) -> Vec<String> {
    let asked = models.asked(Role::Synthesis);
    asked.iter().map(|asked| asked.input().to_owned()).collect()
}

/// A reply whose turn is superseded stops being written: nothing of what the
/// model had not written yet is ever shown or said.
#[tokio::test]
async fn a_superseded_reply_stops_speaking() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [a_long_reply()]);
    models.answer(Role::Synthesis, [Reply::sound(24_000)]);
    let mut voice = TestVoice::start(&models, &[Role::Dialogue, Role::Synthesis]).await?;
    voice.host.say("ゆっくり話して").await?;
    audible(&mut voice.audio).await?;
    voice
        .host
        .call(async |actor| {
            actor.cancel_turn("ene").await;
            Ok(())
        })
        .await?;
    let watched = voice.host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Stopped);
    let reply = models.last(Role::Dialogue)?;
    holds(async || Ok(reply.dropped())).await?;
    assert!(!watched.text.contains("三つ目"), "{}", watched.text);
    assert!(!spoken(&models).concat().contains("三つ目"));
    Ok(())
}

/// A voice that is stopped stops the device alone: what the model still writes is
/// shown and journalled to its end.
#[tokio::test]
async fn a_reply_whose_voice_is_stopped_goes_on_in_writing() -> Result<()> {
    const WORDS: &str = "ゆっくり話して";
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [a_long_reply()]);
    models.answer(Role::Synthesis, [Reply::sound(24_000)]);
    let mut voice = TestVoice::start(&models, &[Role::Dialogue, Role::Synthesis]).await?;
    voice.host.say(WORDS).await?;
    audible(&mut voice.audio).await?;
    voice.host.stop_speaking("ene").await?;
    assert!(!played(&mut voice.audio).await?.ended);
    let watched = voice.host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    let reply = SENTENCES.concat();
    assert_eq!(watched.text, reply, "the stop cut the reply short");
    assert_eq!(
        lines(&voice.host.journal().await?),
        [("user", WORDS), ("assistant", reply.as_str())]
    );
    Ok(())
}

/// A reply that says a sentence, calls a tool and then answers: the remark is kept
/// where it was said, and the voice goes on in the one utterance the turn opened.
#[tokio::test]
async fn a_reply_that_speaks_before_it_calls_a_tool_says_both_parts() -> Result<()> {
    const REMARK: &str = "まずは記憶を調べます。";
    const ANSWER: &str = "調べました、雨だそうです。";
    let models = Scripted::start().await?;
    let search = serde_json::json!({"query": "雨"});
    models.answer(
        Role::Dialogue,
        [
            Reply::say_then_call(REMARK, "memory_search", search),
            Reply::say(ANSWER),
        ],
    );
    models.answer(Role::Synthesis, [Reply::sound(4_800)]);
    let mut voice = TestVoice::start(&models, &[Role::Dialogue, Role::Synthesis]).await?;
    voice.host.say("明日は雨？").await?;
    let watched = voice.host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    let order = [
        watched.showing(REMARK)?,
        watched.keeping(REMARK)?,
        watched.clearing()?,
        watched.showing("調べました")?,
    ];
    assert!(order.is_sorted(), "the turn went out of order: {order:?}");
    assert_eq!(watched.text, ANSWER, "the remark stayed on the screen");
    let journal = voice.host.journal().await?;
    assert_eq!(
        roles(&journal),
        ["user", "assistant", "action", "assistant"]
    );
    assert_eq!(watched.kept(), [REMARK, ANSWER]);
    let played = played(&mut voice.audio).await?;
    assert!(played.ended && played.levels.len() == 2, "{played:?}");
    assert_eq!(spoken(&models).concat(), [REMARK, ANSWER].concat());
    Ok(())
}

/// A quick reply with a gesture: its words stay shown until they are journalled
/// and are said at once, the gesture runs, and the head's answer follows in the
/// same utterance. A gesture slower than the quick reply's budget loses nothing.
#[tokio::test]
async fn a_quick_reply_with_a_gesture_says_its_words_and_runs_the_gesture() -> Result<()> {
    const QUICK: &str = "わかった、手を振るね。";
    const HEAD: &str = "明日は晴れるそうです。";
    let wave = crate::tools::wire_name(&["device", "body.motion"]);
    let models = Scripted::start().await?;
    models.answer(
        Role::QuickReply,
        [Reply::say_then_call(QUICK, &wave, serde_json::json!({}))],
    );
    models.answer(Role::Dialogue, [Reply::say(HEAD)]);
    models.answer(Role::Synthesis, [Reply::sound(4_800)]);
    let mut voice = TestVoice::start(
        &models,
        &[Role::Dialogue, Role::QuickReply, Role::Synthesis],
    )
    .await?;
    let mut device = voice.host.device(vec![gesture()]).await?;
    voice.host.utter("明日は晴れる？", None).await?;
    let operation = device.offered().await?;
    // The utterance goes on in the head's answer and ends while the gesture
    // still runs.
    let played = played(&mut voice.audio).await?;
    assert!(played.ended && played.levels.len() == 2, "{played:?}");
    device.finish(&operation, "{}").await?;
    let watched = voice.host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    let order = [
        watched.showing("わかった")?,
        watched.keeping("わかった")?,
        watched.clearing()?,
        watched.showing("晴れる")?,
    ];
    assert!(order.is_sorted(), "the turn went out of order: {order:?}");
    assert_eq!(watched.kept(), [QUICK, HEAD]);
    let journal = voice.host.journal().await?;
    let mut kept = journal.iter();
    assert!(kept.any(|message| message.role == "action" && message.text.contains(&wave)));
    Ok(())
}

/// A turn nobody typed is said as any other is: sentence by sentence, as it is
/// written.
#[tokio::test]
async fn a_scheduled_turn_is_shown_and_said_as_it_is_written() -> Result<()> {
    const WORDS: &str = "夕方になりました。今日の予定をまとめておきます。";
    let models = Scripted::start().await?;
    let reply = Reply::say(WORDS).paced(Duration::from_millis(80));
    models.answer(Role::Dialogue, [reply]);
    models.answer(Role::Synthesis, [Reply::sound(4_800)]);
    let mut voice = TestVoice::start(&models, &[Role::Dialogue, Role::Synthesis]).await?;
    voice
        .host
        .call(async |actor| {
            let due = Event::ScheduleDue {
                instruction: "今日の予定をまとめて".into(),
            };
            waiting(actor, "evening", due).await?;
            crate::inbox::deliver(actor).await
        })
        .await?;
    let watched = voice.host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    assert!(
        watched.showing("夕方")? < watched.keeping("夕方")?,
        "nothing was shown before the turn was over"
    );
    assert_eq!(watched.text, WORDS);
    assert!(played(&mut voice.audio).await?.ended);
    let asked = models.asked(Role::Synthesis);
    let sentences: Vec<&str> = asked.iter().map(Request::input).collect();
    assert_eq!(
        sentences,
        ["夕方になりました。", "今日の予定をまとめておきます。"]
    );
    Ok(())
}
