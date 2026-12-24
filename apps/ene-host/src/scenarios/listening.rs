//! What the host hears: an utterance, where it is transcribed, and what a
//! transcript then does.
//!
//! A microphone opens a stream, the speaker pauses and goes on, and the end takes
//! what was heard.

use crate::testing::{Reply, Scripted, TestVoice, connect, holds, lines, opened, opened_on};
use anyhow::{Context as _, Result};
use ene_rpc::{self as w, model_selection::Role};

const ANSWER: &str = "フィクスチャ";
const HEARD: &str = "明日の天気を教えて";

#[tokio::test]
async fn a_device_hears_with_the_hosts_transcription_model() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Transcription, [Reply::say(HEARD)]);
    let voice = TestVoice::start(&models, &[Role::Transcription]).await?;
    let companion = voice
        .host
        .call(async |actor| actor.companion("ene").await)
        .await?;
    assert!(
        companion.models.is_empty(),
        "the ear is the host's, not the companion's"
    );
    let heard = voice.hear().await?;
    assert_eq!(heard.text, HEARD);
    assert_ne!(heard.id, "", "the turn that answers it is named");
    Ok(())
}

#[tokio::test]
async fn a_noise_is_answered_by_nobody() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Transcription, [Reply::say("[雑音]"), Reply::say("…")]);
    let voice = TestVoice::start(&models, &[Role::Dialogue, Role::Transcription]).await?;
    for noise in ["[雑音]", "…"] {
        let heard = voice.hear().await?;
        assert_eq!(heard.text, noise);
        assert_eq!(heard.id, "", "a noise started a turn");
    }
    assert!(models.asked(Role::Dialogue).is_empty());
    let journal = voice.host.journal().await?;
    assert!(journal.is_empty(), "a noise was kept: {journal:?}");
    Ok(())
}

#[tokio::test]
async fn an_utterance_without_a_pause_is_transcribed_once_at_its_end() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Transcription, [Reply::say(HEARD)]);
    let voice = TestVoice::start(&models, &[Role::Transcription]).await?;
    let mut microphone = voice.listen().await?;
    microphone.say(opened()).await?;
    for _ in 0..3 {
        microphone.captured(64_000).await?;
    }
    assert!(
        models.asked(Role::Transcription).is_empty(),
        "nothing is transcribed while the speaker talks"
    );
    assert_eq!(microphone.finish().await?.text, HEARD);
    assert_eq!(models.asked(Role::Transcription).len(), 1);
    Ok(())
}

/// Everything a turn needs before it can be answered is made while the speaker
/// pauses, and used as it is when the pause turns out to be the end.
#[tokio::test]
async fn a_pause_prepares_the_turn_that_the_end_starts() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Transcription, [Reply::say(HEARD)]);
    models.answer(Role::Embedding, [Reply::say("")]);
    models.answer(Role::QuickReply, [Reply::say("調べるね。")]);
    models.answer(Role::Dialogue, [Reply::say(ANSWER)]);
    let prepared = [Role::Transcription, Role::Embedding, Role::QuickReply];
    let roles = [&prepared[..], &[Role::Dialogue]].concat();
    let mut voice = TestVoice::start(&models, &roles).await?;
    let mut microphone = voice.listen().await?;
    microphone.say(opened()).await?;
    microphone.captured(30_000).await?;
    microphone.pause().await?;
    let heard = microphone.heard().await?;
    assert_eq!((heard.text.as_str(), heard.is_final), (HEARD, false));
    for role in prepared {
        models.until_asked(role, 1).await?;
    }
    assert!(models.asked(Role::Dialogue).is_empty(), "nobody spoke yet");
    assert_eq!(microphone.finish().await?.text, HEARD);
    let watched = voice.host.watch().await?;
    assert_eq!(watched.kept(), ["調べるね。", ANSWER]);
    for role in prepared {
        assert_eq!(models.asked(role).len(), 1, "{role:?} was asked again");
    }
    Ok(())
}

/// What a pause prepared is worth nothing once the speaker goes on: the quick
/// reply stops being written, and the end is transcribed afresh.
#[tokio::test]
async fn new_audio_forgets_what_a_pause_prepared() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Transcription,
        [Reply::say(HEARD), Reply::say("明日の天気を教えてほしい")],
    );
    models.answer(Role::QuickReply, [Reply::hold()]);
    let roles = [Role::Dialogue, Role::QuickReply, Role::Transcription];
    let voice = TestVoice::start(&models, &roles).await?;
    let mut microphone = voice.listen().await?;
    microphone.say(opened()).await?;
    microphone.captured(4_000).await?;
    microphone.pause().await?;
    assert_eq!(microphone.heard().await?.text, HEARD);
    let quick = models.until_asked(Role::QuickReply, 1).await?;
    microphone.captured(2_000).await?;
    holds(async || Ok(quick[0].dropped()))
        .await
        .context("the quick reply went on after the speaker went on")?;
    assert_eq!(microphone.finish().await?.text, "明日の天気を教えてほしい");
    Ok(())
}

#[tokio::test]
async fn new_audio_cancels_a_slow_pass_so_the_end_never_waits_for_it() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Transcription, [Reply::hold(), Reply::say(HEARD)]);
    let voice = TestVoice::start(&models, &[Role::Transcription]).await?;
    let mut microphone = voice.listen().await?;
    microphone.say(opened()).await?;
    microphone.captured(30_000).await?;
    microphone.pause().await?;
    models.until_asked(Role::Transcription, 1).await?;
    microphone.captured(2_000).await?;
    assert_eq!(microphone.finish().await?.text, HEARD);
    assert_eq!(models.asked(Role::Transcription).len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_stream_that_closes_without_its_end_is_dropped_unheard() -> Result<()> {
    let models = Scripted::start().await?;
    let voice = TestVoice::start(&models, &[Role::Transcription]).await?;
    let mut microphone = voice.listen().await?;
    microphone.say(opened()).await?;
    microphone.captured(4_000).await?;
    assert!(microphone.abandon().await.is_err());
    assert!(models.asked(Role::Transcription).is_empty());
    Ok(())
}

#[tokio::test]
async fn an_utterance_nobody_is_there_to_hear_is_refused() -> Result<()> {
    let models = Scripted::start().await?;
    let voice = TestVoice::start(&models, &[Role::Transcription]).await?;
    voice
        .host
        .call(async |actor| connect(actor, "empty-room", vec![]).await)
        .await?;
    let mut microphone = voice.listen().await?;
    microphone.say(opened_on("empty-room")).await?;
    microphone.captured(8_000).await?;
    assert!(microphone.finish().await.is_err());
    assert!(models.asked(Role::Transcription).is_empty());
    Ok(())
}

#[tokio::test]
async fn a_backchannel_lets_a_reply_in_preparation_go_on_and_a_remark_replaces_it() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Transcription,
        [Reply::say("うん"), Reply::say("ちょっと待って")],
    );
    models.answer(Role::Dialogue, [Reply::hold(), Reply::say(ANSWER)]);
    let voice = TestVoice::start(&models, &[Role::Dialogue, Role::Transcription]).await?;
    voice.host.say(HEARD).await?;
    let preparing = models.until_asked(Role::Dialogue, 1).await?;
    let backchannel = voice.hear().await?;
    assert_eq!(backchannel.id, "", "a backchannel starts no turn");
    assert!(
        !preparing[0].dropped(),
        "a backchannel lets the reply go on"
    );
    let remark = voice.hear().await?;
    assert_ne!(remark.id, "", "a remark is answered");
    holds(async || Ok(preparing[0].dropped()))
        .await
        .context("a remark replaces the reply")
}

/// A companion may answer what it hears with silence, which shows nothing, says
/// nothing and keeps nothing but the person's words.
#[tokio::test]
async fn a_companion_may_let_an_utterance_pass_in_silence() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Transcription, [Reply::say("うん")]);
    models.answer(Role::Dialogue, [Reply::say("<silent/>")]);
    let mut voice = TestVoice::start(
        &models,
        &[Role::Dialogue, Role::Transcription, Role::Synthesis],
    )
    .await?;
    voice.hear().await?;
    let watched = voice.host.watch().await?;
    assert_eq!(watched.turn.outcome, w::Outcome::Completed);
    assert!(watched.showing("").is_err(), "a silence was shown");
    assert!(models.asked(Role::Synthesis).is_empty());
    assert!(voice.audio.try_recv().is_err(), "a silence was heard");
    let prompt = models.last(Role::Dialogue)?.body.to_string();
    assert!(prompt.contains("これは音声入力による発話です"));
    assert!(
        !prompt.contains("他のコンパニオン"),
        "one listener must not be told others are listening"
    );
    assert_eq!(lines(&voice.host.journal().await?), [("user", "うん")]);
    Ok(())
}
