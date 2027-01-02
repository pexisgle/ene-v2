//! Who is speaking, and what the host does when two companions would.
//!
//! One utterance holds the floor at a time: a companion that starts speaking
//! stops the one before it, and an utterance that is over gives the floor back.

use crate::testing::{
    DEVICE, Reply, Scripted, TestHost, TestVoice, activate, add_companion, audible, connect, played,
};
use anyhow::Result;
use ene_rpc::model_selection::Role;

/// Ten seconds of audio, which outlast what a test does over it.
const LONG: usize = 480_000;

/// Adds a second companion, who speaks in the fixture voice on the test device.
async fn add_ken(host: &TestHost) -> Result<()> {
    host.call(async |actor| {
        add_companion(actor, "ken").await?;
        activate(actor, "ken", DEVICE).await
    })
    .await?;
    host.speak_as("ken").await
}

/// Moves `ene` to another device.
async fn move_away(host: &TestHost) -> Result<()> {
    host.call(async |actor| {
        connect(actor, "second-device", vec![]).await?;
        activate(actor, "ene", "second-device").await
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_companion_that_speaks_stops_the_one_before_it() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound(4_800)]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    add_ken(&voice.host).await?;
    let _first = voice.host.open("ene").await?;
    assert_eq!(voice.host.speaking().await?.as_deref(), Some("ene"));
    let second = voice.host.open("ken").await?;
    assert_eq!(voice.host.speaking().await?.as_deref(), Some("ken"));
    let first = played(&mut voice.audio).await?;
    assert!(!first.ended, "ene was not stopped");
    second.send("これが一文目です。".into())?;
    drop(second);
    assert!(played(&mut voice.audio).await?.ended, "ken was cut short");
    voice.host.quiet().await
}

/// An utterance whose engine fails says so and gives the floor back: nothing
/// waits for a voice that will not come.
#[tokio::test]
async fn an_engine_that_fails_ends_the_utterance_with_a_stop() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::refuse()]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    voice.host.speak("ene", "これが一文目です。").await?;
    let played = played(&mut voice.audio).await?;
    assert!(!played.ended && played.pcm.is_empty(), "{played:?}");
    voice.host.quiet().await
}

/// A hook answers what the companion says as it arrives on a device. That device
/// hears it once whoever is speaking is done.
#[tokio::test]
async fn a_plugin_has_a_companion_speak_as_it_arrives_on_a_device() -> Result<()> {
    /// Long enough for the hook to answer while it plays.
    const TWO_SECONDS: usize = 96_000;
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound(TWO_SECONDS)]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    add_ken(&voice.host).await?;
    let folder = voice.host.state().join("plugins/greeter");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("answer.json"), r#"{"say":"ただいま。"}"#)?;
    let answer = serde_json::json!({
        "windows": ["cmd", "/c", "type answer.json"],
        "linux": ["cat", "answer.json"],
        "macos": ["cat", "answer.json"],
    });
    let manifest =
        serde_json::json!({"id": "greeter", "name": "Greeter", "hooks": {"activated": [answer]}});
    std::fs::write(folder.join("plugin.json"), manifest.to_string())?;
    voice.host.plugins.keep_enabled("greeter").await?;

    voice.host.speak("ken", "ずいぶん長い話です。").await?;
    move_away(&voice.host).await?;
    let first = played(&mut voice.audio).await?;
    assert_eq!(first.device, DEVICE);
    assert!(first.ended, "the remark cut somebody short");
    let remark = played(&mut voice.audio).await?;
    assert_eq!(remark.device, "second-device");
    assert!(remark.ended);
    Ok(())
}

/// What the person says next is heard over a companion that is speaking: a
/// backchannel lets it go on, and a remark stops it.
#[tokio::test]
async fn a_backchannel_lets_the_companion_go_on_and_a_remark_stops_it() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound(LONG)]);
    models.answer(
        Role::Transcription,
        [Reply::say("うん"), Reply::say("ちょっと待って")],
    );
    let voice = TestVoice::start(&models, &[Role::Synthesis, Role::Transcription]).await?;
    voice.host.speak("ene", "ずいぶん長い話です。").await?;
    let backchannel = voice.hear().await?;
    assert_eq!(backchannel.text, "うん");
    assert_eq!(backchannel.id, "", "a backchannel starts no turn");
    assert_eq!(voice.host.speaking().await?.as_deref(), Some("ene"));
    let remark = voice.hear().await?;
    assert_ne!(remark.id, "", "a remark is answered");
    voice.host.quiet().await
}

/// A companion that moves is stopped where it was, and goes on where it is.
#[tokio::test]
async fn a_companion_that_moves_devices_stops_on_the_old_one() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(Role::Synthesis, [Reply::sound(LONG), Reply::sound(4_800)]);
    let mut voice = TestVoice::start(&models, &[Role::Synthesis]).await?;
    voice.host.speak("ene", "これが一文目です。").await?;
    audible(&mut voice.audio).await?;
    move_away(&voice.host).await?;
    let interrupted = played(&mut voice.audio).await?;
    assert_eq!(interrupted.device, DEVICE);
    assert!(!interrupted.ended, "the old device was never told to stop");
    voice.host.speak("ene", "これが二文目です。").await?;
    let moved = played(&mut voice.audio).await?;
    assert_eq!(moved.device, "second-device");
    assert_eq!(moved.levels, [2], "the interrupted sentence went on");
    Ok(())
}
