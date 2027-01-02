//! The engines a companion may speak through when they are not a plain speech
//! model: the VOICEVOX Engine, and a server that is told an utterance as it is
//! written.
//!
//! Each answers in its own way, so a test serves it itself and reads which of its
//! methods the host used, and what the device then heard.

use crate::{
    testing::{
        Reply, Scripted, Serving, TestHost, answers, audible, connection_to, holds, played,
        provider, serve,
    },
    voice::wav::encode_wav,
};
use anyhow::{Context as _, Result};
use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    routing::{get, post},
};
use ene_rpc::{self as w, model_selection::Role};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tokio::sync::Notify;

/// A connection to the VOICEVOX Engine at `endpoint`.
fn voicevox(endpoint: &str) -> w::Connection {
    connection_to("engine", provider("voicevox", endpoint))
}

/// What a person who picks a voice sees of the engine, and what its one voice
/// sounds like on the device.
#[tokio::test]
async fn voicevox_offers_its_voices_and_speaks_on_the_device() -> Result<()> {
    let speakers = json!([{"name": "speaker", "styles": [{"id": 3, "name": "normal"}]}]);
    let engine = Router::new()
        .route("/speakers", get(async move || Json(speakers)))
        .route("/audio_query", post(async || Json(json!({}))))
        .route(
            "/synthesis",
            post(async || encode_wav(24_000, &[3, 0, 2, 0].repeat(200))),
        );
    let (_engine, base) = serve(engine).await?;
    let host = TestHost::new().await?;
    host.speak_through(voicevox(&base), "3").await?;
    let (_serving, http, config) = host.served().await?;
    let offered = w::ProviderServiceClient::new(http, config)
        .list_voices(w::ModelSelection {
            role: Role::Synthesis.into(),
            connection_id: "engine".into(),
            ..Default::default()
        })
        .await?
        .into_owned();
    assert_eq!(offered.voices[0].id, "3");

    host.device(vec![]).await?;
    let mut audio = host.audio.subscribe();
    host.speak("ene", "おはようございます。").await?;
    let played = played(&mut audio).await?;
    assert!(played.ended, "the utterance was cut short");
    // The end of an utterance fades out, so only its start is the engine's own.
    assert_eq!(played.pcm.len(), 800);
    assert!(played.pcm.starts_with(&[3, 0, 2, 0]));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a running VOICEVOX Engine"]
async fn an_installed_voicevox_engine_speaks() -> Result<()> {
    let endpoint = std::env::var("ENE_TEST_VOICEVOX_ENDPOINT")?;
    let host = TestHost::new().await?;
    host.speak_through(voicevox(&endpoint), "3").await?;
    host.device(vec![]).await?;
    let mut audio = host.audio.subscribe();
    host.speak("ene", "おはようございます。").await?;
    let played = played(&mut audio).await?;
    assert!(played.ended, "the utterance was cut short");
    assert!(played.pcm.iter().any(|byte| *byte != 0), "it said nothing");
    Ok(())
}

/// A reply is shown and kept while the engine that would say it is still loading
/// its voice.
#[tokio::test]
async fn a_slow_speech_engine_holds_back_no_words() -> Result<()> {
    let loading = Arc::new(Notify::new());
    let engine = Router::new().route(
        "/initialize_speaker",
        post({
            let loading = Arc::clone(&loading);
            async move || {
                loading.notify_one();
                std::future::pending::<()>().await;
            }
        }),
    );
    let (_engine, base) = serve(engine).await?;
    let models = Scripted::start().await?;
    models.answer(Role::Dialogue, [Reply::say("こんにちは。")]);
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    host.speak_through(voicevox(&base), "3").await?;
    host.device(vec![]).await?;
    let _audio = host.audio.subscribe();
    host.say("Hello").await?;
    loading.notified().await;
    assert_eq!(host.watch().await?.kept(), ["こんにちは。"]);
    Ok(())
}

/// A speech server that notes what it is asked, and answers each sentence at a
/// level of its own.
#[derive(Clone, Default)]
struct Engine {
    asked: Arc<Mutex<Vec<String>>>,
    said: Arc<AtomicU8>,
}

impl Engine {
    fn note(&self, asked: &str) {
        self.asked.lock().push(asked.to_owned());
    }

    /// The samples of the next sentence.
    fn speak(&self) -> Vec<u8> {
        vec![self.said.fetch_add(1, Ordering::Relaxed) + 1; 480]
    }

    /// Speaks each piece of text it is told, until it is told that was all.
    async fn converse(self, mut socket: WebSocket) {
        while let Some(Ok(message)) = socket.recv().await {
            let Message::Text(text) = message else {
                continue;
            };
            let told: Value = serde_json::from_str(&text).unwrap();
            let kind = told["type"].as_str().unwrap();
            self.note(kind);
            let answer = match kind {
                "input.text" => {
                    let start = json!({"type": "audio.start", "sample_rate": 24_000});
                    socket.send(start.to_string().into()).await.unwrap();
                    Message::Binary(self.speak().into())
                }
                "input.done" => json!({"type": "session.done"}).to_string().into(),
                _ => continue,
            };
            socket.send(answer).await.unwrap();
        }
        self.note("closed");
    }
}

/// A host that speaks through `engine`, told its utterances the way `speech` says.
async fn openai_voice(engine: &Engine, speech: &str) -> Result<(Serving, TestHost)> {
    let router = Router::new()
        .route(
            "/v1/audio/speech",
            post(async |State(engine): State<Engine>| {
                engine.note("request");
                engine.speak()
            }),
        )
        .route(
            "/v1/audio/speech/stream",
            get(
                async |State(engine): State<Engine>, socket: WebSocketUpgrade| {
                    socket.on_upgrade(async move |socket| engine.converse(socket).await)
                },
            ),
        )
        .with_state(engine.clone());
    let (serving, base) = serve(router).await?;
    let host = TestHost::new().await?;
    let provider = w::ModelProvider {
        settings: answers(&[("speech", speech)]),
        ..provider("openai-compatible", &format!("{base}/v1"))
    };
    host.speak_through(connection_to("engine", provider), "fixture")
        .await?;
    host.device(vec![]).await?;
    Ok((serving, host))
}

/// A server that is told an utterance as it is written says it over one socket,
/// and any other is asked for it sentence by sentence.
#[tokio::test]
async fn an_utterance_is_told_over_one_socket_or_asked_for_by_the_sentence() -> Result<()> {
    for (speech, asked) in [
        (
            "stream",
            &["session.config", "input.text", "input.text", "input.done"][..],
        ),
        ("sentence", &["request", "request"][..]),
    ] {
        let engine = Engine::default();
        let (_serving, host) = openai_voice(&engine, speech).await?;
        let mut audio = host.audio.subscribe();
        let queue = host.open("ene").await?;
        queue.send("これが一文目です。".into())?;
        queue.send("これが二文目です。".into())?;
        drop(queue);
        let played = played(&mut audio).await?;
        assert!(played.ended, "the utterance was cut short");
        assert_eq!(played.levels, [1, 2], "the sentences played out of order");
        assert_eq!(engine.asked.lock()[..asked.len()], *asked);
    }
    Ok(())
}

#[tokio::test]
async fn a_stopped_utterance_closes_the_socket_it_was_said_over() -> Result<()> {
    let engine = Engine::default();
    let (_serving, host) = openai_voice(&engine, "stream").await?;
    let mut audio = host.audio.subscribe();
    let queue = host.open("ene").await?;
    queue.send("これが一文目です。".into())?;
    audible(&mut audio).await?;
    host.stop_speaking("ene").await?;
    holds(async || Ok(engine.asked.lock().contains(&"closed".into())))
        .await
        .context("the server was left in its session")
}
