use super::*;

fn voice_fixture_router() -> axum::Router {
    use axum::{Json, Router, body::Bytes, routing::post};
    use serde_json::{Value, json};

    Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(|body: Bytes| async move {
                assert!(body.windows(4).any(|window| window == b"RIFF"));
                Json(json!({"text":"The microphone fixture"}))
            }),
        )
        .route(
            "/v1/audio/speech",
            post(|Json(request): Json<Value>| async move {
                assert_eq!(request["input"], "The speaker fixture");
                assert_eq!(request["voice"], "fixture-voice");
                assert_eq!(request["response_format"], "pcm");
                (
                    [("content-type", "application/octet-stream")],
                    vec![1_u8, 0, 2, 0],
                )
            }),
        )
}

/// Publishes the voice fixture, gives the character its fixture voice, and
/// selects the given roles on one fixture connection.
async fn seed_voice_roles(actor: &mut Actor, endpoint: String, roles: &[Role]) -> Result<()> {
    let mut character = actor.snapshot().await?.characters.remove(0);
    character.voice = "fixture-voice".into();
    actor
        .put_character(w::CharacterChange {
            character: Some(character).into(),
            ..Default::default()
        })
        .await?;
    seed_models(actor, endpoint, roles, None).await?;
    Ok(())
}

/// Publishes the voice fixture, gives the character its fixture voice, and
/// selects the synthesis and transcription models.
async fn seed_voice_provider(actor: &mut Actor, endpoint: String) -> Result<()> {
    seed_voice_roles(actor, endpoint, &[Role::Synthesis, Role::Transcription]).await
}

/// Registers the audio fixture device and activates each companion on it. Returns
/// the generation of the last activation.
async fn activate_audio_device(actor: &mut Actor, companions: &[&str]) -> Result<u64> {
    crate::device::register_device(
        actor,
        device_change(w::Device {
            id: "test-audio".into(),
            ..Default::default()
        }),
    )
    .await?;
    let mut generation = 0;
    for companion in companions {
        generation = crate::device::activate(
            actor,
            w::ActivationRequest {
                companion_id: (*companion).into(),
                device_id: "test-audio".into(),
                ..Default::default()
            },
        )
        .await?
        .generation;
    }
    Ok(generation)
}

fn mic_capture(generation: u64) -> crate::voice::AudioCapture {
    crate::voice::AudioCapture {
        device: "test-audio".into(),
        generation,
        rate: 16_000,
        pcm: vec![1, 0, 2, 0],
        diagnostic: false,
        finalize: true,
    }
}

#[tokio::test]
async fn voice_provider_transcribes_input_and_streams_pcm_to_the_active_device() -> Result<()> {
    use std::time::Duration;

    let router = voice_fixture_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (generation, mut audio) = host
        .call(move |actor| {
            Box::pin(async move {
                seed_voice_provider(actor, endpoint).await?;
                let generation = activate_audio_device(actor, &["ene"]).await?;
                Ok((generation, actor.audio.subscribe()))
            })
        })
        .await?;
    let input = crate::voice::transcribe_capture(&host, mic_capture(generation)).await?;
    assert_eq!(input.text, "The microphone fixture");
    assert_ne!(input.id, "");
    assert!(
        crate::voice::transcribe_capture(&host, mic_capture(generation + 1))
            .await
            .is_err()
    );
    host.call(|actor| {
        Box::pin(crate::voice::speak(
            actor,
            w::SpeakRequest {
                companion_id: "ene".into(),
                text: "The speaker fixture".into(),
                ..Default::default()
            },
        ))
    })
    .await?;
    let (first, end) = tokio::time::timeout(Duration::from_secs(5), async {
        let first = loop {
            let item = audio.recv().await?;
            if !item.output.pcm.is_empty() {
                break item;
            }
        };
        let end = audio.recv().await?;
        Ok::<_, anyhow::Error>((first, end))
    })
    .await??;
    assert_eq!(first.device_id, "test-audio");
    assert_eq!(first.output.pcm, vec![1, 0, 2, 0]);
    assert_eq!(first.output.sample_rate, 24_000);
    assert_eq!(first.output.generation, generation);
    assert!(end.output.end);
    assert_eq!(first.output.utterance_id, end.output.utterance_id);
    host.shutdown.cancel();
    actor.await?;
    fixture.abort();
    Ok(())
}

/// Publishes the unreachable synthesis fixture and gives both companions a voice.
async fn seed_speech_floor(actor: &mut Actor) -> Result<()> {
    let first = seed_models(
        actor,
        "http://127.0.0.1:9/v1".into(),
        &[Role::Synthesis],
        None,
    )
    .await?;
    actor
        .put_companion(w::CompanionChange {
            companion: Some(w::Companion {
                id: "ken".into(),
                character_id: "ene".into(),
                name: "ケン".into(),
                models: first.models,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn the_speech_floor_serializes_companions_and_releases_on_completion() -> Result<()> {
    use std::time::Duration;

    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (_audio, _first) = host
        .call(|actor| {
            Box::pin(async move {
                seed_speech_floor(actor).await?;
                activate_audio_device(actor, &["ene", "ken"]).await?;
                let audio = actor.audio.subscribe();
                let first = crate::voice::speech_queue(actor, "ene")
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("no speech queue for the first companion"))?;
                assert_eq!(
                    actor
                        .speech
                        .floor
                        .as_ref()
                        .map(|(companion, _)| companion.as_str()),
                    Some("ene")
                );
                Ok((audio, first))
            })
        })
        .await?;
    let (queue, floor, stopped) = host
        .call(|actor| {
            Box::pin(async move {
                let queue = crate::voice::speech_queue(actor, "ken")
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("no speech queue for the second companion"))?;
                Ok((
                    queue,
                    actor.speech.floor.clone(),
                    actor.speech.speaking.contains_key("ene"),
                ))
            })
        })
        .await?;
    let Some((companion, _utterance)) = floor else {
        anyhow::bail!("the second companion never took the floor");
    };
    assert_eq!(companion, "ken");
    assert!(!stopped, "the previous companion must stop speaking");
    drop(queue);
    // A finished utterance releases the floor.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let floor = host
                .call(|actor| Box::pin(async move { Ok(actor.speech.floor.clone()) }))
                .await?;
            if floor.is_none() {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

struct VoiceDevice {
    audio: futures_util::stream::BoxStream<'static, Result<w::AudioOutput>>,
    _server: tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
}

impl VoiceDevice {
    async fn recv(&mut self) -> Result<w::AudioOutput> {
        use futures_util::StreamExt as _;
        self.audio.next().await.context("audio stream ended")?
    }
}

async fn voicevox_device(
    root: &std::path::Path,
    endpoint: String,
) -> Result<(Host, tokio::task::JoinHandle<()>, VoiceDevice)> {
    let (host, actor) = start(root).await?;
    let (generation, id) = host
        .call(move |actor| {
            Box::pin(async move {
                let connection = actor
                    .put_connection(w::ConnectionChange {
                        connection: Some(w::Connection {
                            name: "Voice test".into(),
                            adapter: "voicevox".into(),
                            endpoint,
                            enabled: true,
                            kind: w::ProviderKind::Model.into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                let mut companion = actor.companion("ene").await?;
                companion.models.push(w::ModelSelection {
                    role: Role::Synthesis.into(),
                    model: "3".into(),
                    connection_id: connection.id.clone(),
                    ..Default::default()
                });
                companion.voice_override = Some(w::VoiceOverride {
                    speaker: Some("3".into()),
                    ..Default::default()
                })
                .into();
                actor
                    .put_companion(w::CompanionChange {
                        companion: Some(companion).into(),
                        ..Default::default()
                    })
                    .await?;
                let generation = activate_audio_device(actor, &["ene"]).await?;
                Ok((generation, connection.id))
            })
        })
        .await?;
    let (rpc, server) = crate::server::test_endpoint(host.clone()).await?;
    let (http, config) = w::connect(&rpc, "test-token")?;
    let voices = w::SettingsServiceClient::new(http.clone(), config.clone())
        .models(w::ModelListRequest {
            id,
            role: Role::Synthesis.into(),
            ..Default::default()
        })
        .await?
        .into_owned();
    anyhow::ensure!(
        voices.ids.iter().any(|id| id.starts_with("3:")),
        "missing advertised voice"
    );
    let voice = w::VoiceServiceClient::new(http, config);
    let mut events = voice
        .output(w::AudioSubscription {
            device_id: "test-audio".into(),
            generation,
            ..Default::default()
        })
        .await?;
    voice
        .speak(w::SpeakRequest {
            companion_id: "ene".into(),
            text: "おはようございます。".into(),
            ..Default::default()
        })
        .await?;
    let audio = async_stream::try_stream! {
        while let Some(packet) = events.message::<w::AudioOutput>().await? {
            yield packet.to_owned_message();
        }
    };
    Ok((
        host,
        actor,
        VoiceDevice {
            audio: Box::pin(audio),
            _server: server,
        },
    ))
}

#[tokio::test]
async fn voicevox_speech_reaches_the_device() -> Result<()> {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use std::time::Duration;
    let routes = Router::new()
        .route("/version", get(|| async { "0.0.0" }))
        .route(
            "/speakers",
            get(|| async { Json(json!([{"name":"speaker","styles":[{"id":3,"name":"normal"}]}])) }),
        )
        .route("/audio_query", post(|| async { Json(json!({})) }))
        .route(
            "/synthesis",
            post(|Json(query): Json<Value>| async move {
                assert_eq!(query["outputStereo"], false);
                crate::voice::wav::encode_wav(24_000, &[3, 0, 2, 0]).unwrap()
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let _fixture = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, routes).await
    }));
    let root = tempfile::tempdir()?;
    let (host, actor, mut audio) = voicevox_device(root.path(), endpoint).await?;
    let pcm = tokio::time::timeout(Duration::from_secs(15), async {
        let mut pcm = Vec::new();
        loop {
            let packet = audio.recv().await?;
            pcm.extend(packet.pcm);
            if packet.end {
                break Ok::<_, anyhow::Error>(pcm);
            }
        }
    })
    .await??;
    assert_eq!(pcm, [3, 0, 2, 0]);
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a running VOICEVOX Engine"]
async fn installed_voicevox_engine_speaks() -> Result<()> {
    let root = tempfile::tempdir()?;
    let endpoint = std::env::var("ENE_TEST_VOICEVOX_ENDPOINT")?;
    let (host, actor, mut audio) = voicevox_device(root.path(), endpoint).await?;
    let samples = tokio::time::timeout(std::time::Duration::from_secs(90), async {
        let mut samples = 0;
        loop {
            let packet = audio.recv().await?;
            if packet.end {
                break;
            }
            samples += packet
                .pcm
                .as_chunks::<2>()
                .0
                .iter()
                .filter(|sample| **sample != [0, 0])
                .count();
        }
        Ok::<_, anyhow::Error>(samples)
    })
    .await??;
    assert!(samples > 0, "actual engine produced speech");
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

// ---- Latency fixtures: interim passes, speculative reuse, lookahead, e2e. ----

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering as Counting},
    },
    time::{Duration, Instant},
};

/// The voice client one latency fixture drives through the real Connect API.
type VoiceClient = w::VoiceServiceClient<connectrpc::client::HttpClient>;

/// How long a latency test waits for an answer before it calls it a failure.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(8);

/// One PCM chunk the fixture microphone captured.
fn mic(generation: u64, pcm: Vec<u8>) -> w::AudioInput {
    w::AudioInput {
        device_id: "test-audio".into(),
        generation,
        sample_rate: 16_000,
        pcm,
        ..Default::default()
    }
}

/// A transcription fixture server: it counts its requests and answers from a
/// script, so a test decides what the recognizer hears and how often.
#[derive(Default)]
struct TranscriptionScript {
    requests: AtomicUsize,
    answers: parking_lot::Mutex<std::collections::VecDeque<String>>,
}

/// The transcription answers one scripted server hands out, in order.
fn scripted_transcriptions(answers: &[&str]) -> (axum::Router, Arc<TranscriptionScript>) {
    use axum::{Json, extract::State, routing::post};
    use serde_json::json;
    let script = Arc::new(TranscriptionScript {
        requests: AtomicUsize::new(0),
        answers: parking_lot::Mutex::new(
            answers.iter().map(|answer| (*answer).to_owned()).collect(),
        ),
    });
    let router = axum::Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(
                move |State(script): State<Arc<TranscriptionScript>>| async move {
                    script.requests.fetch_add(1, Counting::Relaxed);
                    let answer = script
                        .answers
                        .lock()
                        .pop_front()
                        .unwrap_or_else(|| "フィクスチャ".into());
                    Json(json!({"text": answer}))
                },
            ),
        )
        .with_state(Arc::clone(&script));
    (router, script)
}

/// One speech fixture server: it records when each sentence's request arrived
/// and answers with `bytes` of PCM whose samples all read `index + 1`, so a
/// test can tell the sentences of one utterance apart by their audio.
#[derive(Default)]
struct SpeechLog {
    requests: AtomicUsize,
    arrivals: parking_lot::Mutex<Vec<(serde_json::Value, Instant)>>,
}

fn logged_speech(
    log: Arc<SpeechLog>,
    first_byte_delay: Duration,
    bytes: usize,
    chunk_delay: Duration,
) -> axum::Router {
    use axum::{Json, body::Body, extract::State, response::IntoResponse, routing::post};
    use serde_json::Value;
    async fn answer(
        State(parts): State<(Arc<SpeechLog>, Duration, usize, Duration)>,
        Json(request): Json<Value>,
    ) -> impl IntoResponse {
        let (log, first_delay, bytes, chunk_delay) = parts;
        let index = log.requests.fetch_add(1, Counting::Relaxed);
        log.arrivals
            .lock()
            .push((request["input"].clone(), Instant::now()));
        let sample = u8::try_from(index + 1).unwrap_or(255);
        let stream = async_stream::stream! {
            tokio::time::sleep(first_delay).await;
            yield Ok::<_, std::io::Error>(bytes::Bytes::from(vec![sample; bytes]));
            tokio::time::sleep(chunk_delay).await;
        };
        (
            [("content-type", "application/octet-stream")],
            Body::from_stream(stream),
        )
    }
    axum::Router::new().route(
        "/v1/audio/speech",
        post(answer).with_state((log, first_byte_delay, bytes, chunk_delay)),
    )
}

/// A voice-latency fixture: the models, the active device, the audio tap and
/// the Connect clients the latency tests drive.
struct Latency {
    host: Host,
    running: tokio::task::JoinHandle<()>,
    audio: tokio::sync::broadcast::Receiver<crate::voice::AudioPacket>,
    voice: VoiceClient,
    generation: u64,
    _root: tempfile::TempDir,
    _server: tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
}

/// Boots the host on the fixture provider and answers everything a latency
/// test drives: the roles, the active device, the audio tap and the client.
async fn latency(base: String, roles: &[Role]) -> Result<Latency> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let roles = roles.to_vec();
    let (audio, generation) = host
        .call(move |actor| {
            Box::pin(async move {
                seed_voice_roles(actor, format!("{base}/v1"), &roles).await?;
                let generation = activate_audio_device(actor, &["ene"]).await?;
                Ok::<_, anyhow::Error>((actor.audio.subscribe(), generation))
            })
        })
        .await?;
    let (rpc, server) = crate::server::test_endpoint(host.clone()).await?;
    let (http, config) = w::connect(&rpc, "test-token")?;
    Ok(Latency {
        host,
        running,
        audio,
        voice: w::VoiceServiceClient::new(http, config),
        generation,
        _root: root,
        _server: server,
    })
}

/// Reads the next packet that carries audible PCM, with when it arrived.
async fn audible(
    audio: &mut tokio::sync::broadcast::Receiver<crate::voice::AudioPacket>,
) -> Result<(w::AudioOutput, Instant)> {
    let packet = tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let packet = audio.recv().await?;
            if !packet.output.pcm.is_empty() {
                return Ok::<_, anyhow::Error>(packet.output);
            }
        }
    })
    .await??;
    Ok((packet, Instant::now()))
}

/// Reads the next packet that marks the end or the stop of an utterance.
async fn marker(
    audio: &mut tokio::sync::broadcast::Receiver<crate::voice::AudioPacket>,
) -> Result<w::AudioOutput> {
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let packet = audio.recv().await?;
            if packet.output.end || packet.output.stop {
                return Ok::<_, anyhow::Error>(packet.output);
            }
        }
    })
    .await?
}

/// Reads transcriptions off an open input stream until one matches `is_final`.
///
/// The receiving half of a bidi stream has no nameable type outside the
/// generated client, so the loop is a macro the callers expand in place.
macro_rules! transcribed {
    ($receive:expr, $is_final:expr) => {{
        tokio::time::timeout(ANSWER_TIMEOUT, async {
            loop {
                let Some(message) = $receive.message::<w::Transcription>().await? else {
                    anyhow::bail!("the input stream ended early");
                };
                let message = message.to_owned_message();
                if message.is_final == $is_final {
                    return Ok::<_, anyhow::Error>(message);
                }
            }
        })
        .await??
    }};
}

#[tokio::test]
async fn commit_cancels_a_slow_interim_without_waiting_for_it() -> Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let interim_started = Arc::new(tokio::sync::Notify::new());
    let router = {
        let requests = Arc::clone(&requests);
        let interim_started = Arc::clone(&interim_started);
        axum::Router::new().route(
            "/v1/audio/transcriptions",
            axum::routing::post(move || {
                let requests = Arc::clone(&requests);
                let interim_started = Arc::clone(&interim_started);
                async move {
                    // The interim pass hangs for three seconds; every request
                    // after it answers at once.
                    if requests.fetch_add(1, Counting::Relaxed) == 0 {
                        interim_started.notify_one();
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                    axum::Json(serde_json::json!({"text": "確定"}))
                }
            }),
        )
    };
    let (fixture, base) = serve(router).await?;
    let floor = latency(base, &[Role::Transcription]).await?;
    let stream = floor.voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    // Enough audio for an interim pass; wait until it is in flight, then commit.
    send.send(mic(floor.generation, vec![0; 30_000])).await?;
    tokio::time::timeout(ANSWER_TIMEOUT, interim_started.notified()).await?;
    send.send(w::AudioInput {
        commit: true,
        ..mic(floor.generation, Vec::new())
    })
    .await?;
    send.close_send();
    let committed = Instant::now();
    let final_transcript = transcribed!(&mut receive, true);
    let answered = committed.elapsed();
    assert_eq!(final_transcript.text, "確定");
    assert!(final_transcript.is_final);
    assert!(
        answered < Duration::from_millis(800),
        "the commit waited {answered:?} behind the slow interim pass"
    );
    eprintln!("commit answered in {answered:?} while the interim still slept");
    assert_eq!(requests.load(Counting::Relaxed), 2);
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// A speculative transcript that covers all the buffered audio is reused by a
/// commit that adds none: the recognizer answers a single request.
async fn speculation_is_reused(
    voice: &VoiceClient,
    generation: u64,
    requests: &AtomicUsize,
) -> Result<()> {
    let stream = voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(w::AudioInput {
        speculative: true,
        ..mic(generation, vec![0; 30_000])
    })
    .await?;
    let hint = transcribed!(&mut receive, false);
    assert_eq!(hint.text, "明日の天気を教えて");
    assert!(
        hint.turn_complete_hint,
        "a complete request hints at the turn's end"
    );
    let after_speculation = requests.load(Counting::Relaxed);
    assert_eq!(after_speculation, 1);
    // The commit adds no audio, so the speculation already covers it all.
    send.send(w::AudioInput {
        commit: true,
        ..mic(generation, Vec::new())
    })
    .await?;
    send.close_send();
    let final_transcript = transcribed!(&mut receive, true);
    assert_eq!(final_transcript.text, "明日の天気を教えて");
    assert_eq!(
        requests.load(Counting::Relaxed),
        after_speculation,
        "the commit reused the speculative transcript without another STT call"
    );
    Ok(())
}

/// A mid-clause transcript leaves the turn open: no early-commit hint.
async fn incomplete_speculation_does_not_hint(voice: &VoiceClient, generation: u64) -> Result<()> {
    let stream = voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(w::AudioInput {
        speculative: true,
        ..mic(generation, vec![0; 4_000])
    })
    .await?;
    let hint = transcribed!(&mut receive, false);
    assert_eq!(hint.text, "えーと、明日の");
    assert!(
        !hint.turn_complete_hint,
        "a mid-clause transcript must leave the turn open"
    );
    drop(send);
    Ok(())
}

/// Audio the speaker added after the speculation forces the commit to
/// transcribe afresh: the stale speculation is worth nothing.
async fn audio_after_the_speculation_forces_a_fresh_transcript(
    voice: &VoiceClient,
    generation: u64,
    requests: &AtomicUsize,
) -> Result<()> {
    let stream = voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(w::AudioInput {
        speculative: true,
        ..mic(generation, vec![0; 4_000])
    })
    .await?;
    let hint = transcribed!(&mut receive, false);
    assert_eq!(hint.text, "センテンス三");
    let before_commit = requests.load(Counting::Relaxed);
    send.send(mic(generation, vec![0; 2_000])).await?;
    send.send(w::AudioInput {
        commit: true,
        ..mic(generation, Vec::new())
    })
    .await?;
    send.close_send();
    let final_transcript = transcribed!(&mut receive, true);
    assert_eq!(final_transcript.text, "フィクスチャ");
    assert_eq!(
        requests.load(Counting::Relaxed),
        before_commit + 1,
        "a stale speculation is transcribed afresh"
    );
    Ok(())
}

#[tokio::test]
async fn speculative_stt_is_reused_on_commit_and_emits_turn_complete_hint() -> Result<()> {
    let (router, script) =
        scripted_transcriptions(&["明日の天気を教えて", "えーと、明日の", "センテンス三"]);
    let (fixture, base) = serve(router).await?;
    let floor = latency(base, &[Role::Transcription]).await?;
    speculation_is_reused(&floor.voice, floor.generation, &script.requests).await?;
    incomplete_speculation_does_not_hint(&floor.voice, floor.generation).await?;
    audio_after_the_speculation_forces_a_fresh_transcript(
        &floor.voice,
        floor.generation,
        &script.requests,
    )
    .await?;
    assert_eq!(script.requests.load(Counting::Relaxed), 4);
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn lookahead_synthesizes_the_next_sentence_while_the_first_is_playing_and_cancels_on_stop()
-> Result<()> {
    // 1.5 s of 24 kHz 16-bit mono PCM, one distinct sample byte per sentence.
    const SENTENCE_BYTES: usize = 72_000;
    let log = Arc::new(SpeechLog::default());
    let router = logged_speech(
        Arc::clone(&log),
        Duration::ZERO,
        SENTENCE_BYTES,
        Duration::ZERO,
    );
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(base, &[Role::Synthesis]).await?;
    let sentences = [
        "これが一文目のずいぶん長いセンテンスです。",
        "これが二文目のずいぶん長いセンテンスです。",
        "これが三文目のずいぶん長いセンテンスです。",
    ];
    let queue = floor
        .host
        .call(|actor| Box::pin(crate::voice::speech_queue(actor, "ene")))
        .await?
        .context("no speech queue")?;
    for sentence in sentences {
        queue.send(sentence.into()).await?;
    }
    drop(queue);
    let (first, started) = audible(&mut floor.audio).await?;
    // Sentence 2's synthesis request must arrive while sentence 1 is playing.
    let second_arrival = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            if let Some((_, at)) = log.arrivals.lock().get(1) {
                return Ok::<_, anyhow::Error>(*at);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("sentence 2 was not prefetched within 500 ms of sentence 1")??;
    let lookahead = second_arrival.duration_since(started);
    assert!(
        lookahead < Duration::from_millis(500),
        "sentence 2's synthesis arrived {lookahead:?} into sentence 1's 1.5 s"
    );
    assert_eq!(log.arrivals.lock()[0].0, sentences[0]);
    // The audio arrives cleanly, one sentence after another, until the end.
    let audio = &mut floor.audio;
    let heard = tokio::time::timeout(ANSWER_TIMEOUT, async {
        let mut heard = vec![first.pcm[0]];
        loop {
            let packet = audio.recv().await?.output;
            if packet.end || packet.stop {
                return Ok::<_, anyhow::Error>((heard, packet));
            }
            if packet.pcm.is_empty() {
                continue;
            }
            let sample = packet.pcm[0];
            if heard.last() != Some(&sample) {
                heard.push(sample);
            }
        }
    })
    .await??;
    let (heard, ended) = heard;
    assert_eq!(heard, [1_u8, 2, 3], "the sentences played out of order");
    assert!(ended.end);
    // A stop cancels playback and prefetch promptly.
    let queue = floor
        .host
        .call(|actor| Box::pin(crate::voice::speech_queue(actor, "ene")))
        .await?
        .context("no speech queue for the second utterance")?;
    for sentence in &sentences[..2] {
        queue.send((*sentence).into()).await?;
    }
    drop(queue);
    audible(&mut floor.audio).await?;
    let stopped_at = Instant::now();
    floor
        .host
        .call(|actor| {
            Box::pin(async move {
                crate::voice::stop_speech(actor, "ene");
                Ok::<_, anyhow::Error>(())
            })
        })
        .await?;
    let stop = marker(&mut floor.audio).await?;
    assert!(stop.stop);
    let stopped_for = stopped_at.elapsed();
    assert!(
        stopped_for < Duration::from_millis(500),
        "stop took {stopped_for:?} to cancel the utterance"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(packet) = floor.audio.try_recv() {
        assert!(
            packet.output.pcm.is_empty(),
            "audio kept flowing after the stop marker"
        );
    }
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// The SSE stream one chat fixture answers with: `reply` in deltas of eight
/// characters, `gap` apart, closed by a stop chunk and `[DONE]`.
fn chat_sse(reply: &str, gap: Duration) -> axum::body::Body {
    let mut events: Vec<String> = reply
        .chars()
        .collect::<Vec<_>>()
        .chunks(8)
        .map(|piece| {
            format!(
                "data: {{\"id\":\"reply-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"fixture\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":null}}]}}\n\n",
                piece.iter().collect::<String>()
            )
        })
        .collect();
    events.push(
        "data: {\"id\":\"reply-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".into(),
    );
    events.push("data: [DONE]\n\n".into());
    let stream = async_stream::stream! {
        for event in events {
            yield Ok::<_, std::io::Error>(bytes::Bytes::from(event));
            tokio::time::sleep(gap).await;
        }
    };
    axum::body::Body::from_stream(stream)
}

/// The fixture provider one benchmark turn runs against: a 180 ms STT, a
/// 120 ms embedding, a streaming chat fixture and a 120 ms TTFB speech server.
fn benchmark_router(reply: &str) -> (axum::Router, Arc<AtomicUsize>, Arc<SpeechLog>) {
    const STT: Duration = Duration::from_millis(180);
    const EMBEDDING: Duration = Duration::from_millis(120);
    const TTFB: Duration = Duration::from_millis(120);
    const DELTA: Duration = Duration::from_millis(20);
    let reply = reply.to_owned();
    let chat = Arc::new(AtomicUsize::new(0));
    let log = Arc::new(SpeechLog::default());
    let router = axum::Router::new()
        .route(
            "/v1/audio/transcriptions",
            axum::routing::post(|| async move {
                tokio::time::sleep(STT).await;
                axum::Json(serde_json::json!({"text": "明日の天気はどうかな？"}))
            }),
        )
        .route(
            "/v1/embeddings",
            axum::routing::post(|| async move {
                tokio::time::sleep(EMBEDDING).await;
                let vector = vec![0.5; 8];
                axum::Json(serde_json::json!({
                    "object": "list", "model": "fixture",
                    "usage": {"prompt_tokens": 1, "total_tokens": 1},
                    "data": [{"object": "embedding", "index": 0, "embedding": vector}]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post({
                let chat = Arc::clone(&chat);
                move || {
                    let chat = Arc::clone(&chat);
                    async move {
                        chat.fetch_add(1, Counting::Relaxed);
                        (
                            [("content-type", "text/event-stream")],
                            chat_sse(&reply, DELTA),
                        )
                    }
                }
            }),
        )
        .merge(logged_speech(
            Arc::clone(&log),
            TTFB,
            24_000,
            Duration::ZERO,
        ));
    (router, chat, log)
}

#[tokio::test]
async fn voice_turn_end_to_end_latency_benchmark() -> Result<()> {
    let reply = "なるほど、これは面白い質問ですね。すぐに調べてお答えしますね。";
    let (router, chat, log) = benchmark_router(reply);
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(
        base,
        &[
            Role::Dialogue,
            Role::Embedding,
            Role::Synthesis,
            Role::Transcription,
        ],
    )
    .await?;
    // One remembered fact, so the speculative recall embeds something.
    floor
        .host
        .call(|actor| {
            Box::pin(crate::memory::change_memory(
                actor,
                remember("昨日は近所の公園を散歩しました", 10),
            ))
        })
        .await?;
    let stream = floor.voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(w::AudioInput {
        speculative: true,
        ..mic(floor.generation, vec![0; 8_000])
    })
    .await?;
    let hint = transcribed!(&mut receive, false);
    assert_eq!(hint.text, "明日の天気はどうかな？");
    assert!(hint.turn_complete_hint, "the benchmark request is complete");
    // The VAD hangover the client would spend before committing, while the
    // speculative STT, recall and draft overlap underneath it.
    tokio::time::sleep(Duration::from_millis(250)).await;
    send.send(w::AudioInput {
        commit: true,
        ..mic(floor.generation, Vec::new())
    })
    .await?;
    send.close_send();
    let committed = Instant::now();
    let final_transcript = transcribed!(&mut receive, true);
    assert_eq!(final_transcript.text, "明日の天気はどうかな？");
    let (first_audio, first_audio_at) = audible(&mut floor.audio).await?;
    let commit_to_first_audio = committed.elapsed();
    // The gap between the last chunk of sentence 1 and the first of sentence 2.
    let audio = &mut floor.audio;
    let spoken = tokio::time::timeout(ANSWER_TIMEOUT, async {
        let mut last = (first_audio.pcm[0], first_audio_at);
        let mut gap = None;
        let ended = loop {
            let packet = audio.recv().await?.output;
            let at = Instant::now();
            if packet.end || packet.stop {
                break packet;
            }
            if packet.pcm.is_empty() {
                continue;
            }
            let sample = packet.pcm[0];
            if sample != last.0 {
                gap = Some(at - last.1);
            }
            last = (sample, at);
        };
        Ok::<_, anyhow::Error>((ended, gap))
    })
    .await??;
    let (ended, gap) = spoken;
    assert!(ended.end, "the utterance ended without its end marker");
    let inter_sentence_gap = gap.context("the reply spoke a single sentence")?;
    eprintln!(
        "commit_to_first_audio_ms = {}",
        commit_to_first_audio.as_millis()
    );
    eprintln!("inter_sentence_gap_ms = {}", inter_sentence_gap.as_millis());
    assert!(
        commit_to_first_audio < Duration::from_millis(500),
        "the sequential waterfall would have taken 820 ms; commit waited {commit_to_first_audio:?} for its first audio"
    );
    assert!(
        inter_sentence_gap < Duration::from_millis(200),
        "sentence 2 followed sentence 1 only after {inter_sentence_gap:?}"
    );
    // The speculation paid for the whole pipeline: one STT call, one draft.
    assert_eq!(
        log.requests.load(Counting::Relaxed),
        2,
        "each spoken sentence was synthesized exactly once"
    );
    assert_eq!(chat.load(Counting::Relaxed), 1, "the draft was reused");
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// The messages the fixture companion's journal holds, as `(role, text)`.
async fn journal_rows(host: &Host) -> Result<Vec<(String, String)>> {
    host.call(|actor| {
        let db = actor.db.clone();
        Box::pin(async move {
            Ok(sqlx::query_as(
                "SELECT role, text FROM conversation_messages WHERE companion_id='ene'",
            )
            .fetch_all(&db)
            .await?)
        })
    })
    .await
}

#[tokio::test]
async fn batch_only_voice_transcribes_once_at_commit() -> Result<()> {
    let (router, script) = scripted_transcriptions(&["明日の夕飯、何が食べたいかある？"]);
    let (fixture, base) = serve(router).await?;
    let floor = latency(base, &[Role::Transcription]).await?;
    let stream = floor.voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    // Six seconds of speech in chunks an interim pass would transcribe at
    // once, each telling the host to save the recognizer for the commit.
    for _ in 0..3 {
        send.send(w::AudioInput {
            batch_only: true,
            turn_detect_ms: 14,
            ..mic(floor.generation, vec![0; 64_000])
        })
        .await?;
    }
    assert_eq!(
        script.requests.load(Counting::Relaxed),
        0,
        "a batch-only stream transcribes nothing while the speaker talks"
    );
    send.send(w::AudioInput {
        commit: true,
        batch_only: true,
        turn_detect_ms: 14,
        ..mic(floor.generation, Vec::new())
    })
    .await?;
    send.close_send();
    let final_transcript = transcribed!(&mut receive, true);
    assert_eq!(final_transcript.text, "明日の夕飯、何が食べたいかある？");
    assert!(final_transcript.is_final);
    assert_eq!(
        script.requests.load(Counting::Relaxed),
        1,
        "the commit is the batch-only stream's one and only transcription"
    );
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn a_non_actionable_transcript_never_starts_a_dialogue_turn() -> Result<()> {
    let (router, script) = scripted_transcriptions(&["[雑音]", "…"]);
    let chat = Arc::new(AtomicUsize::new(0));
    let router = router.route(
        "/v1/chat/completions",
        axum::routing::post({
            let chat = Arc::clone(&chat);
            move || {
                let chat = Arc::clone(&chat);
                async move {
                    chat.fetch_add(1, Counting::Relaxed);
                    (
                        [("content-type", "text/event-stream")],
                        chat_sse("フィクスチャ", Duration::ZERO),
                    )
                }
            }
        }),
    );
    let (fixture, base) = serve(router).await?;
    let floor = latency(base, &[Role::Dialogue, Role::Transcription]).await?;
    for noise in ["[雑音]", "…"] {
        let stream = floor.voice.input().await?;
        let (mut send, mut receive) = stream.into_split();
        send.send(mic(floor.generation, vec![0; 8_000])).await?;
        send.send(w::AudioInput {
            commit: true,
            ..mic(floor.generation, Vec::new())
        })
        .await?;
        send.close_send();
        let final_transcript = transcribed!(&mut receive, true);
        assert_eq!(final_transcript.text, noise);
        assert_eq!(
            final_transcript.id, "",
            "a noise tag answers the client without a dialogue turn"
        );
    }
    assert_eq!(script.requests.load(Counting::Relaxed), 2);
    assert_eq!(
        chat.load(Counting::Relaxed),
        0,
        "no LLM call answers a non-actionable transcript"
    );
    let journal = journal_rows(&floor.host).await?;
    assert!(
        journal.is_empty(),
        "no message may enter the journal: {journal:?}"
    );
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// The fixture a silent backchannel talks to: it hears `うん`, answers
/// `<silent/>`, records the prompt it was asked, and counts the dialogue and
/// speech requests the turn must not make.
fn silent_backchannel_router() -> (
    axum::Router,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<parking_lot::Mutex<serde_json::Value>>,
) {
    let chat = Arc::new(AtomicUsize::new(0));
    let speech = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(parking_lot::Mutex::new(serde_json::Value::Null));
    let router = axum::Router::new()
        .route(
            "/v1/audio/transcriptions",
            axum::routing::post(|| async { axum::Json(serde_json::json!({"text": "うん"})) }),
        )
        .route(
            "/v1/chat/completions",
            axum::routing::post({
                let (chat, captured) = (Arc::clone(&chat), Arc::clone(&captured));
                move |axum::Json(request): axum::Json<serde_json::Value>| {
                    let (chat, captured) = (Arc::clone(&chat), Arc::clone(&captured));
                    async move {
                        chat.fetch_add(1, Counting::Relaxed);
                        *captured.lock() = request;
                        (
                            [("content-type", "text/event-stream")],
                            chat_sse("<silent/>", Duration::ZERO),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/audio/speech",
            axum::routing::post({
                let speech = Arc::clone(&speech);
                move || {
                    let speech = Arc::clone(&speech);
                    async move {
                        speech.fetch_add(1, Counting::Relaxed);
                        (
                            [("content-type", "application/octet-stream")],
                            vec![1_u8, 0, 2, 0],
                        )
                    }
                }
            }),
        );
    (router, chat, speech, captured)
}

/// One spoken turn against a fixture that hears `うん` and answers
/// `<silent/>`: the single-companion voice path must show and speak nothing.
#[tokio::test]
async fn a_single_companion_silent_backchannel_streams_no_text_and_speaks_nothing() -> Result<()> {
    let (router, chat, speech, captured) = silent_backchannel_router();
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(
        base,
        &[Role::Dialogue, Role::Transcription, Role::Synthesis],
    )
    .await?;
    let mut events = floor
        .host
        .call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
        .await?;
    let stream = floor.voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(mic(floor.generation, vec![0; 8_000])).await?;
    send.send(w::AudioInput {
        commit: true,
        ..mic(floor.generation, Vec::new())
    })
    .await?;
    send.close_send();
    let final_transcript = transcribed!(&mut receive, true);
    assert_eq!(final_transcript.text, "うん");
    // The turn ends without one visible delta and without one failed state.
    let mut deltas = Vec::new();
    let outcome = tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let event = events.recv().await?;
            match event.payload {
                Some(Payload::Delta(part)) => deltas.push(part.text),
                // The turn announces that it is running before it streams;
                // only the verdict that follows ends the wait.
                Some(Payload::Turn(turn)) if turn.outcome != w::Outcome::Running => {
                    break Ok::<_, anyhow::Error>(turn);
                }
                _ => {}
            }
        }
    })
    .await??;
    assert_eq!(outcome.companion_id, "ene");
    assert_eq!(outcome.outcome, w::Outcome::Completed);
    assert!(
        deltas.iter().all(String::is_empty),
        "a silent backchannel must not show any text: {deltas:?}"
    );
    assert_eq!(chat.load(Counting::Relaxed), 1, "the model answered once");
    assert_eq!(
        speech.load(Counting::Relaxed),
        0,
        "a silent backchannel synthesizes nothing"
    );
    assert!(
        floor.audio.try_recv().is_err(),
        "no audio packet may reach the device"
    );
    let prompt = captured.lock().to_string();
    assert!(
        prompt.contains("これは音声入力による発話です"),
        "the single-companion voice instruction must reach the prompt"
    );
    assert!(
        !prompt.contains("他のコンパニオン"),
        "one listener must not be told others are listening"
    );
    let journal = journal_rows(&floor.host).await?;
    assert_eq!(
        journal,
        vec![("user".to_owned(), "うん".to_owned())],
        "a silent backchannel appends no assistant message"
    );
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}
