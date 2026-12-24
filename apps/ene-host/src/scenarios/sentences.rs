//! The sentences of one utterance: what the engine is asked for, and when.
//!
//! A reply becomes sentences, and the engine is read at its own pace while the
//! device plays what it already has.

use crate::testing::{Reply, Request, Scripted, TestVoice, audible, played, playing, until};
use anyhow::{Context as _, Result};
use ene_rpc::{audio_output::Event, model_selection::Role};
use std::time::Duration;

const SENTENCES: [&str; 3] = [
    "これが一文目のずいぶん長いセンテンスです。",
    "これが二文目のずいぶん長いセンテンスです。",
    "これが三文目のずいぶん長いセンテンスです。",
];

/// Says `sentences` as one utterance of `ene`.
async fn say(voice: &TestVoice, sentences: &[&str]) -> Result<()> {
    let queue = voice.host.open("ene").await?;
    for sentence in sentences {
        queue.send((*sentence).into())?;
    }
    Ok(())
}

/// When the engine had answered a request to its end.
fn answered(request: &Request) -> Result<std::time::Instant> {
    request.answered().context("the sentence was never over")
}

#[tokio::test]
async fn a_voice_that_has_not_started_waits_while_the_speaker_talks() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound(4_800)]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    let listening = crate::voice::listener::Listening::start(&voice.host, "test-device".into());
    say(&voice, &SENTENCES[..1]).await?;
    // The engine makes the sentence while the person is still talking.
    until(async || {
        let asked = models.asked(Role::Synthesis);
        Ok(asked.first().and_then(Request::answered))
    })
    .await?;
    let early = tokio::time::timeout(Duration::from_millis(400), audible(&mut voice.audio)).await;
    assert!(early.is_err(), "the voice started over the speaker");
    drop(listening);
    audible(&mut voice.audio).await?;
    Ok(())
}

/// Every sentence is made once, in the order of the reply, and the next one while
/// the one before it still plays.
#[tokio::test]
async fn the_next_sentence_is_made_while_the_one_before_it_plays() -> Result<()> {
    /// About a second and a half of audio.
    const LONG: usize = 72_000;
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound(LONG)]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    say(&voice, &SENTENCES).await?;
    let played = played(&mut voice.audio).await?;
    assert!(played.ended);
    assert_eq!(
        played.levels,
        [1, 2, 3],
        "the sentences played out of order"
    );
    let asked = models.asked(Role::Synthesis);
    let inputs: Vec<&str> = asked.iter().map(Request::input).collect();
    assert_eq!(inputs, SENTENCES);
    let made = answered(&asked[1])?.duration_since(asked[0].at);
    assert!(
        made < playing(LONG),
        "sentence 2 was ready only {made:?} after sentence 1 was asked for"
    );
    Ok(())
}

/// Nothing audible follows the stop the device is told of.
#[tokio::test]
async fn a_stopped_utterance_falls_silent_at_once() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound(72_000)]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    say(&voice, &SENTENCES).await?;
    audible(&mut voice.audio).await?;
    voice.host.stop_speaking("ene").await?;
    assert!(!played(&mut voice.audio).await?.ended);
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(packet) = voice.audio.try_recv() {
        assert!(
            !matches!(packet.output.event, Some(Event::Audio(_))),
            "audio followed the stop"
        );
    }
    Ok(())
}

/// A sentence is asked for once the engine is done with the one before it: two
/// at once would split the engine, and the one the listener hears would drop
/// below real time and break up.
#[tokio::test]
async fn the_engine_makes_one_sentence_at_a_time() -> Result<()> {
    let models = Scripted::start().await?;
    let slow = Reply::sound_in(3, 8_000).paced(Duration::from_millis(200));
    models.answer(Role::Synthesis, [slow]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    say(&voice, &SENTENCES[..2]).await?;
    let asked = models.until_asked(Role::Synthesis, 2).await?;
    assert!(
        asked[1].at >= answered(&asked[0])?,
        "sentence 2 was asked for while the engine was still answering sentence 1"
    );
    assert_eq!(played(&mut voice.audio).await?.levels, [1, 2]);
    Ok(())
}

/// The engine is read at its own pace, not at the pace the device plays: four
/// seconds of audio, in pieces small enough to fill any buffer on the way, are
/// read well inside the time they take to play.
#[tokio::test]
async fn a_sentence_is_read_from_the_engine_faster_than_it_plays() -> Result<()> {
    const PIECE: usize = 4_096;
    const PIECES: usize = 48;
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound_in(PIECES, PIECE)]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    say(&voice, &SENTENCES[..2]).await?;
    let asked = models.until_asked(Role::Synthesis, 2).await?;
    let read = answered(&asked[0])?.duration_since(asked[0].at);
    assert!(
        read < playing(PIECES * PIECE) / 2,
        "sentence 1 took {read:?} to read"
    );
    assert_eq!(played(&mut voice.audio).await?.levels, [1, 2]);
    Ok(())
}
