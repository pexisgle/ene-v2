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
    seed_models(actor, endpoint, roles, None).await?;
    let mut companion = actor.companion("ene").await?;
    speak_as(&mut companion, "fixture-voice");
    actor.put_companion(companion).await?;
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
    crate::device::connect(actor, "test-audio", vec![]).await?;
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

async fn mic_capture(host: &Host, generation: u64) -> Result<w::Transcription> {
    crate::voice::transcribe_capture(host, "test-audio", generation, vec![1, 0, 2, 0]).await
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
    let input = mic_capture(&host, generation).await?;
    assert_eq!(input.text, "The microphone fixture");
    assert_ne!(input.id, "");
    assert!(mic_capture(&host, generation + 1).await.is_err());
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
        .put_companion(w::Companion {
            id: "ken".into(),
            name: "ケン".into(),
            models: first.models,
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
                    .put_connection(w::Connection {
                        name: "Voice test".into(),
                        adapter: "voicevox".into(),
                        endpoint,
                        enabled: true,
                        kind: w::ProviderKind::Model.into(),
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
                speak_as(&mut companion, "3");
                actor.put_companion(companion).await?;
                let generation = activate_audio_device(actor, &["ene"]).await?;
                Ok((generation, connection.id))
            })
        })
        .await?;
    let (rpc, server) = crate::server::test_endpoint(host.clone()).await?;
    let (http, config) = w::connect(&rpc, "test-token")?;
    let voices = w::ProviderServiceClient::new(http.clone(), config.clone())
        .get_model(w::ModelListRequest {
            id,
            role: Role::Synthesis.into(),
            model: "voicevox".into(),
            ..Default::default()
        })
        .await?
        .into_owned();
    anyhow::ensure!(
        voices.voices.voices.iter().any(|voice| voice.id == "3"),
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

// ---- Latency fixtures: pauses, reuse, lookahead, e2e. ----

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

/// How long a whole utterance's final transcript may take. It answers only
/// after the audio, the recognizer and the actor have each had their turn, and
/// a loaded machine stretches every one of them, so the deadline guards
/// against a hang rather than against a slow turn.
const UTTERANCE_TIMEOUT: Duration = Duration::from_secs(30);

/// The start of an utterance on the fixture microphone.
fn opened(generation: u64) -> w::AudioInput {
    let start = w::AudioStart {
        device_id: "test-audio".into(),
        generation,
        sample_rate: 16_000,
        ..Default::default()
    };
    w::AudioInput {
        event: Some(start.into()),
        ..Default::default()
    }
}

/// One PCM chunk the fixture microphone captured.
fn mic(pcm: Vec<u8>) -> w::AudioInput {
    w::AudioInput {
        event: Some(w::audio_input::Event::Pcm(pcm)),
        ..Default::default()
    }
}

/// The speaker paused.
fn paused() -> w::AudioInput {
    w::AudioInput {
        event: Some(w::audio_input::Event::Pause(Box::default())),
        ..Default::default()
    }
}

/// The speaker finished.
fn ended() -> w::AudioInput {
    w::AudioInput {
        event: Some(w::audio_input::Event::End(Box::default())),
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
                // The recording is read to its end: answering before that closes the
                // connection under a client that is still sending.
                move |State(script): State<Arc<TranscriptionScript>>,
                      _recording: axum::body::Bytes| async move {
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

/// One speech fixture server: it records every request's sentence and arrival
/// time, and answers with `bytes` of PCM whose samples all read one level, so a
/// test can tell the sentences of one utterance apart by their audio.
#[derive(Default)]
struct SpeechLog {
    requests: AtomicUsize,
    arrivals: parking_lot::Mutex<Vec<(serde_json::Value, Instant)>>,
}

/// The sample level the fixture answers one sentence with.
///
/// A sentence the fixture was scripted with answers at its own place in the
/// script - the order the reply wrote the sentences in - so a test names the
/// level of a sentence without depending on the order its request arrived in.
/// Only a sentence the script does not name falls back to the order its request
/// arrived in.
fn speech_level(script: &[String], input: &serde_json::Value, arrival: usize) -> u8 {
    let place = script
        .iter()
        .position(|sentence| input.as_str() == Some(sentence.as_str()));
    match place {
        Some(place) => place + 1,
        None => script.len() + arrival + 1,
    }
    .try_into()
    .unwrap_or(u8::MAX)
}

/// The state one speech fixture's handler reads: the log, the sentences it
/// answers by their place in the script, and the timings of its answer.
type SpeechParts = (Arc<SpeechLog>, Arc<Vec<String>>, Duration, usize, Duration);

/// The speech fixture one latency test drives, scripted with the sentences its
/// answers identify: a sentence outside `script` answers at the level its
/// arrival order earns.
fn logged_speech(
    log: Arc<SpeechLog>,
    script: &[&str],
    first_byte_delay: Duration,
    bytes: usize,
    chunk_delay: Duration,
) -> axum::Router {
    use axum::{Json, body::Body, extract::State, response::IntoResponse, routing::post};
    use serde_json::Value;
    let script = Arc::new(
        script
            .iter()
            .map(|sentence| (*sentence).to_owned())
            .collect::<Vec<_>>(),
    );
    async fn answer(
        State(parts): State<SpeechParts>,
        Json(request): Json<Value>,
    ) -> impl IntoResponse {
        let (log, script, first_delay, bytes, chunk_delay) = parts;
        let arrival = log.requests.fetch_add(1, Counting::Relaxed);
        log.arrivals
            .lock()
            .push((request["input"].clone(), Instant::now()));
        let sample = speech_level(&script, &request["input"], arrival);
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
        post(answer).with_state((log, script, first_byte_delay, bytes, chunk_delay)),
    )
}

/// What one streamed speech fixture has seen: every sentence it was asked for
/// and when the request arrived, and when each answer's stream ended.
#[derive(Default)]
struct StreamedLog {
    arrived: parking_lot::Mutex<Vec<(String, Instant)>>,
    finished: parking_lot::Mutex<Vec<(usize, Instant)>>,
}

/// What a streamed speech fixture had seen when a test last looked.
struct StreamedSeen {
    arrived: Vec<(String, Instant)>,
    finished: Vec<(usize, Instant)>,
}

impl StreamedLog {
    /// Everything the fixture has seen so far.
    fn seen(&self) -> StreamedSeen {
        StreamedSeen {
            arrived: self.arrived.lock().clone(),
            finished: self.finished.lock().clone(),
        }
    }
}

/// A speech fixture that answers each request in `pieces` pieces of
/// `piece_bytes` - the first `first_byte_delay` after the request, the rest
/// `piece_delay` apart - and records when each request arrived and when its
/// answer's stream ended.
///
/// Every answer carries one sample level of its own - its place in the order the
/// requests arrived - so a test can tell two sentences' audio apart.
fn streamed_speech(
    log: Arc<StreamedLog>,
    pieces: usize,
    piece_bytes: usize,
    first_byte_delay: Duration,
    piece_delay: Duration,
) -> axum::Router {
    use axum::{Json, body::Body, extract::State, response::IntoResponse, routing::post};
    use serde_json::Value;
    type Parts = (Arc<StreamedLog>, usize, usize, Duration, Duration);
    async fn answer(State(parts): State<Parts>, Json(request): Json<Value>) -> impl IntoResponse {
        let (log, pieces, piece_bytes, first_byte_delay, piece_delay) = parts;
        let place = {
            let mut arrived = log.arrived.lock();
            let place = arrived.len();
            arrived.push((
                request["input"].as_str().unwrap_or_default().to_owned(),
                Instant::now(),
            ));
            place
        };
        let level = u8::try_from(place + 1).unwrap_or(u8::MAX);
        let log = Arc::clone(&log);
        let stream = async_stream::stream! {
            tokio::time::sleep(first_byte_delay).await;
            for piece in 0..pieces {
                if piece > 0 {
                    tokio::time::sleep(piece_delay).await;
                }
                yield Ok::<_, std::io::Error>(bytes::Bytes::from(vec![level; piece_bytes]));
            }
            // The answer is over once the stream stops yielding, which is what
            // the host's last read of it follows.
            log.finished.lock().push((place, Instant::now()));
        };
        (
            [("content-type", "application/octet-stream")],
            Body::from_stream(stream),
        )
    }
    axum::Router::new().route(
        "/v1/audio/speech",
        post(answer).with_state((log, pieces, piece_bytes, first_byte_delay, piece_delay)),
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

/// Reads packets off the audio tap until the utterance ends, and answers the
/// sample levels its sentences spoke at, in the order they were heard.
///
/// A sentence that joins another is ramped in, so a packet's level and not its
/// first sample is what says which sentence it belongs to.
async fn heard_levels(
    audio: &mut tokio::sync::broadcast::Receiver<crate::voice::AudioPacket>,
) -> Result<Vec<u8>> {
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        let mut heard: Vec<u8> = Vec::new();
        loop {
            let packet = match audio.recv().await {
                Ok(packet) => packet,
                // A test that reads the tap late has missed packets, not the
                // audio it is waiting for.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => return Err(error.into()),
            };
            if packet.output.end || packet.output.stop {
                return Ok::<_, anyhow::Error>(heard);
            }
            let level = packet
                .output
                .pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| i16::from_le_bytes(*sample))
                .filter(|sample| *sample > 0)
                .max()
                .map_or(0, |sample| u8::try_from(sample >> 8).unwrap_or(u8::MAX));
            if level != 0 && heard.last() != Some(&level) {
                heard.push(level);
            }
        }
    })
    .await?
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
    ($receive:expr, $is_final:expr) => {{ transcribed!($receive, $is_final, ANSWER_TIMEOUT) }};
    ($receive:expr, $is_final:expr, $timeout:expr) => {{
        tokio::time::timeout($timeout, async {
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
async fn new_audio_cancels_a_slow_pass_so_the_end_never_waits_for_it() -> Result<()> {
    let requests = Arc::new(AtomicUsize::new(0));
    let pass_started = Arc::new(tokio::sync::Notify::new());
    let router = {
        let requests = Arc::clone(&requests);
        let pass_started = Arc::clone(&pass_started);
        axum::Router::new().route(
            "/v1/audio/transcriptions",
            axum::routing::post(move || {
                let requests = Arc::clone(&requests);
                let pass_started = Arc::clone(&pass_started);
                async move {
                    // The pass at the pause hangs for three seconds; every
                    // request after it answers at once.
                    if requests.fetch_add(1, Counting::Relaxed) == 0 {
                        pass_started.notify_one();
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
    send.send(opened(floor.generation)).await?;
    send.send(mic(vec![0; 30_000])).await?;
    send.send(paused()).await?;
    tokio::time::timeout(ANSWER_TIMEOUT, pass_started.notified()).await?;
    // The speaker went on, so the pass covers too little and the end starts
    // afresh instead of waiting for it.
    send.send(mic(vec![0; 2_000])).await?;
    send.send(ended()).await?;
    send.close_send();
    let ended_at = Instant::now();
    let final_transcript = transcribed!(&mut receive, true);
    let answered = ended_at.elapsed();
    assert_eq!(final_transcript.text, "確定");
    assert!(
        answered < Duration::from_millis(800),
        "the end waited {answered:?} behind the slow pass"
    );
    assert_eq!(requests.load(Counting::Relaxed), 2);
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// A pass at a pause that covers all the audio is reused by an end that adds
/// none: the recognizer answers a single request.
async fn a_pause_is_reused(
    voice: &VoiceClient,
    generation: u64,
    requests: &AtomicUsize,
) -> Result<()> {
    let stream = voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(opened(generation)).await?;
    send.send(mic(vec![0; 30_000])).await?;
    send.send(paused()).await?;
    let heard = transcribed!(&mut receive, false);
    assert_eq!(heard.text, "明日の天気を教えて");
    let after_pause = requests.load(Counting::Relaxed);
    assert_eq!(after_pause, 1);
    send.send(ended()).await?;
    send.close_send();
    let final_transcript = transcribed!(&mut receive, true);
    assert_eq!(final_transcript.text, "明日の天気を教えて");
    assert_eq!(
        requests.load(Counting::Relaxed),
        after_pause,
        "the end reused the transcript made at the pause"
    );
    Ok(())
}

/// Audio the speaker added after the pause forces the end to transcribe
/// afresh.
async fn audio_after_the_pause_forces_a_fresh_transcript(
    voice: &VoiceClient,
    generation: u64,
    requests: &AtomicUsize,
) -> Result<()> {
    let stream = voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(opened(generation)).await?;
    send.send(mic(vec![0; 4_000])).await?;
    send.send(paused()).await?;
    let heard = transcribed!(&mut receive, false);
    assert_eq!(heard.text, "センテンス二");
    let before_end = requests.load(Counting::Relaxed);
    send.send(mic(vec![0; 2_000])).await?;
    send.send(ended()).await?;
    send.close_send();
    let final_transcript = transcribed!(&mut receive, true);
    assert_eq!(final_transcript.text, "フィクスチャ");
    assert_eq!(
        requests.load(Counting::Relaxed),
        before_end + 1,
        "a stale pass is transcribed afresh"
    );
    Ok(())
}

/// A stream that closes without its end is dropped unheard.
async fn a_stream_closed_without_its_end_is_dropped(
    voice: &VoiceClient,
    generation: u64,
    requests: &AtomicUsize,
) -> Result<()> {
    let stream = voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    let before = requests.load(Counting::Relaxed);
    send.send(opened(generation)).await?;
    send.send(mic(vec![0; 4_000])).await?;
    send.close_send();
    let answer =
        tokio::time::timeout(ANSWER_TIMEOUT, receive.message::<w::Transcription>()).await??;
    assert!(answer.is_none(), "a dropped utterance answers nothing");
    assert_eq!(requests.load(Counting::Relaxed), before);
    Ok(())
}

#[tokio::test]
async fn a_transcript_made_at_a_pause_is_reused_at_the_end() -> Result<()> {
    let (router, script) = scripted_transcriptions(&["明日の天気を教えて", "センテンス二"]);
    let (fixture, base) = serve(router).await?;
    let floor = latency(base, &[Role::Transcription]).await?;
    a_pause_is_reused(&floor.voice, floor.generation, &script.requests).await?;
    audio_after_the_pause_forces_a_fresh_transcript(
        &floor.voice,
        floor.generation,
        &script.requests,
    )
    .await?;
    a_stream_closed_without_its_end_is_dropped(&floor.voice, floor.generation, &script.requests)
        .await?;
    assert_eq!(script.requests.load(Counting::Relaxed), 3);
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
    let sentences = [
        "これが一文目のずいぶん長いセンテンスです。",
        "これが二文目のずいぶん長いセンテンスです。",
        "これが三文目のずいぶん長いセンテンスです。",
    ];
    let log = Arc::new(SpeechLog::default());
    // The fixture answers each sentence at its own place in this script, so the
    // level a packet carries names the sentence it belongs to.
    let router = logged_speech(
        Arc::clone(&log),
        &sentences,
        Duration::ZERO,
        SENTENCE_BYTES,
        Duration::ZERO,
    );
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(base, &[Role::Synthesis]).await?;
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
    // The request is found by its text: sentence 3's may arrive alongside it.
    let second_arrival = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            let asked = log
                .arrivals
                .lock()
                .iter()
                .find(|(input, _)| input.as_str() == Some(sentences[1]))
                .map(|(_, at)| *at);
            if let Some(at) = asked {
                return Ok::<_, anyhow::Error>(at);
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
    // Every sentence speaks at a level of its own - its place in the fixture's
    // script, and not the order its request arrived in - and one that joins
    // another is ramped in, so a packet's level, and not its first sample, which
    // a ramp silences, is what says which sentence it belongs to.
    let audio = &mut floor.audio;
    let heard = tokio::time::timeout(ANSWER_TIMEOUT, async {
        let mut heard = vec![first.pcm[0]];
        loop {
            let packet = audio.recv().await?.output;
            if packet.end || packet.stop {
                return Ok::<_, anyhow::Error>((heard, packet));
            }
            let level = packet
                .pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| i16::from_le_bytes(*sample))
                .filter(|sample| *sample > 0)
                .max()
                .map_or(0, |sample| u8::try_from(sample >> 8).unwrap_or(u8::MAX));
            if level != 0 && heard.last() != Some(&level) {
                heard.push(level);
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
            &[],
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
    send.send(opened(floor.generation)).await?;
    send.send(mic(vec![0; 8_000])).await?;
    send.send(paused()).await?;
    let heard = transcribed!(&mut receive, false);
    assert_eq!(heard.text, "明日の天気はどうかな？");
    // The wait the client spends deciding the speaker is done, while the
    // transcript, recall and draft overlap underneath it.
    tokio::time::sleep(Duration::from_millis(250)).await;
    send.send(ended()).await?;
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
async fn an_utterance_without_a_pause_is_transcribed_once_at_its_end() -> Result<()> {
    let (router, script) = scripted_transcriptions(&["明日の夕飯、何が食べたいかある？"]);
    let (fixture, base) = serve(router).await?;
    let floor = latency(base, &[Role::Transcription]).await?;
    let stream = floor.voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(opened(floor.generation)).await?;
    for _ in 0..3 {
        send.send(mic(vec![0; 64_000])).await?;
    }
    assert_eq!(
        script.requests.load(Counting::Relaxed),
        0,
        "nothing is transcribed while the speaker talks"
    );
    send.send(ended()).await?;
    send.close_send();
    let final_transcript = transcribed!(&mut receive, true, UTTERANCE_TIMEOUT);
    assert_eq!(final_transcript.text, "明日の夕飯、何が食べたいかある？");
    assert_eq!(script.requests.load(Counting::Relaxed), 1);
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
        send.send(opened(floor.generation)).await?;
        send.send(mic(vec![0; 8_000])).await?;
        send.send(ended()).await?;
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
    send.send(opened(floor.generation)).await?;
    send.send(mic(vec![0; 8_000])).await?;
    send.send(ended()).await?;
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

/// A reply whose turn is superseded mid-stream stops speaking.
///
/// The reply streams one sentence at a time while the listener interrupts, as a
/// superseding input does: the turn is cancelled, and nothing of the sentences
/// the model had not written yet is ever shown or synthesized.
#[tokio::test]
async fn a_superseded_reply_stops_speaking() -> Result<()> {
    const SENTENCES: [&str; 3] = [
        "これは一つ目のずいぶん長いセンテンスで、まだまだ続きます。",
        "これは二つ目のずいぶん長いセンテンスで、こちらも続きます。",
        "これは三つ目のずいぶん長いセンテンスで、ここで終わります。",
    ];
    let reply = SENTENCES.concat();
    let log = Arc::new(SpeechLog::default());
    let router = axum::Router::new()
        .route(
            "/v1/chat/completions",
            axum::routing::post({
                let reply = reply.clone();
                move || {
                    let reply = reply.clone();
                    async move {
                        (
                            [("content-type", "text/event-stream")],
                            chat_sse(&reply, Duration::from_millis(250)),
                        )
                    }
                }
            }),
        )
        .merge(logged_speech(
            Arc::clone(&log),
            &[],
            Duration::ZERO,
            24_000,
            Duration::ZERO,
        ));
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(base, &[Role::Dialogue, Role::Synthesis]).await?;
    let mut events = floor
        .host
        .call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
        .await?;
    // One typed message the turn streams and speaks.
    floor
        .host
        .call(|actor| {
            Box::pin(actor.send(w::SendRequest {
                companion_id: "ene".into(),
                text: "ゆっくり話して".into(),
                ..Default::default()
            }))
        })
        .await?;
    // The first sentence reaches the device while the rest is still streaming.
    audible(&mut floor.audio).await?;
    let speaking = log.requests.load(Counting::Relaxed);
    assert_eq!(speaking, 1, "the reply must open with its first sentence");
    // The listener interrupts, which is what a superseding turn does first.
    floor
        .host
        .call(|actor| {
            Box::pin(async move {
                actor.cancel_turn("ene").await;
                Ok::<_, anyhow::Error>(())
            })
        })
        .await?;
    // The whole of the rest of the reply would have streamed by now.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let spoken: Vec<serde_json::Value> = log
        .arrivals
        .lock()
        .iter()
        .map(|(input, _)| input.clone())
        .collect();
    assert_eq!(
        log.requests.load(Counting::Relaxed),
        speaking,
        "the superseded reply kept speaking: {spoken:?}"
    );
    // And the client was shown nothing of the sentence that followed.
    let mut shown = String::new();
    while let Ok(event) = events.try_recv() {
        if let Some(Payload::Delta(delta)) = event.payload {
            shown.push_str(&delta.text);
        }
    }
    assert!(
        !shown.contains("三つ目"),
        "the superseded reply kept streaming: {shown}"
    );
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// A sentence's synthesis waits for the engine stream of the one before it.
///
/// The first sentence answers slowly and in pieces, so its first audio and the
/// end of its answer are far apart. The second sentence's request must not reach
/// the engine before that answer is over there: two sentences synthesized at
/// once would split the engine, and the stream the listener is hearing would drop
/// below real time and break up.
#[tokio::test]
async fn the_second_sentence_reaches_the_engine_only_after_the_first_finished_there() -> Result<()>
{
    const FIRST_BYTE: Duration = Duration::from_millis(300);
    const PIECE_GAP: Duration = Duration::from_millis(200);
    let log = Arc::new(StreamedLog::default());
    let router = streamed_speech(Arc::clone(&log), 3, 8_000, FIRST_BYTE, PIECE_GAP);
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(base, &[Role::Synthesis]).await?;
    let sentences = [
        "これが一文目のセンテンスです。",
        "これが二文目のセンテンスです。",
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
    // The first sentence speaks only after the fixture's own delay.
    let (first, _first_audio_at) = audible(&mut floor.audio).await?;
    assert_eq!(first.pcm[0], 1, "the reply opens with its first sentence");
    // Only once the engine has finished the first sentence is the second asked
    // for.
    let seen = tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let seen = log.seen();
            if seen.arrived.len() > 1 && !seen.finished.is_empty() {
                return Ok::<_, anyhow::Error>(seen);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await??;
    let (asked_at, first_finished) = (seen.arrived[0].1, seen.finished[0].1);
    let streaming = first_finished.duration_since(asked_at);
    assert!(
        streaming >= PIECE_GAP * 2,
        "the first answer streamed for only {streaming:?}, so its first audio and its end were the same moment"
    );
    let second_asked_at = seen.arrived[1].1;
    assert!(
        second_asked_at >= first_finished,
        "sentence 2 was asked for {:?} before the engine finished sentence 1",
        first_finished.duration_since(second_asked_at)
    );
    assert_eq!(seen.arrived[0].0, sentences[0]);
    // Both sentences play, in the order the reply wrote them.
    let heard = heard_levels(&mut floor.audio).await?;
    assert_eq!(heard, [1_u8, 2]);
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// The engine is read at its own pace, not at the pace the device plays.
///
/// The first sentence is four seconds of audio answered at once, in pieces small
/// enough to fill any buffer between the engine and playback. Reading it only as
/// it plays would hold the end of its engine stream back for seconds; the second
/// sentence's request must instead arrive while the first sentence has played a
/// fraction of itself.
#[tokio::test]
async fn the_first_sentence_is_drained_while_its_playback_is_still_going() -> Result<()> {
    /// About 85 ms of 24 kHz 16-bit mono audio, one packet of it.
    const PIECE_BYTES: usize = 4_096;
    /// Just over four seconds of audio, so playback is far behind the engine.
    const PIECES: usize = 48;
    let log = Arc::new(StreamedLog::default());
    let router = streamed_speech(
        Arc::clone(&log),
        PIECES,
        PIECE_BYTES,
        Duration::ZERO,
        Duration::ZERO,
    );
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(base, &[Role::Synthesis]).await?;
    let sentences = [
        "これが一文目のセンテンスです。",
        "これが二文目のセンテンスです。",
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
    // The device starts on the first sentence, which has seconds to play.
    let (first, started) = audible(&mut floor.audio).await?;
    assert_eq!(first.pcm[0], 1, "the reply opens with its first sentence");
    let seen = tokio::time::timeout(Duration::from_millis(1_000), async {
        loop {
            let seen = log.seen();
            if seen.arrived.len() > 1 {
                return Ok::<_, anyhow::Error>(seen);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("sentence 2 was asked for only once sentence 1 had played out")??;
    let asked = seen.arrived[1].1.duration_since(started);
    let playing = Duration::from_secs_f64(
        (PIECES * PIECE_BYTES) as f64 / f64::from(crate::voice::WIRE_RATE) / 2.,
    );
    assert!(
        asked < playing / 2,
        "sentence 2 was asked for {asked:?} into sentence 1's {playing:?}, so the engine was read at the device's pace"
    );
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

/// A VOICEVOX fixture that records the synthesis bodies it is asked with.
fn recording_voicevox(bodies: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>) -> axum::Router {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    Router::new()
        .route("/version", get(|| async { "0.7.0" }))
        .route(
            "/audio_query",
            post(|| async {
                Json(json!({
                    "speedScale": 1.0,
                    "pitchScale": 0.0,
                    "intonationScale": 1.0,
                    "prePhonemeLength": 0.5,
                    "postPhonemeLength": 0.5,
                    "outputStereo": false,
                }))
            }),
        )
        .route(
            "/synthesis",
            post(move |Json(query): Json<Value>| {
                let bodies = Arc::clone(&bodies);
                async move {
                    bodies.lock().push(query);
                    crate::voice::wav::encode_wav(24_000, &[3, 0, 2, 0]).expect("wav")
                }
            }),
        )
}

/// Points the fixture companion at the VOICEVOX fixture and answers the queue
/// its sentences go to.
async fn voicevox_speech_queue(
    host: &Host,
    endpoint: String,
) -> Result<tokio::sync::mpsc::Sender<String>> {
    host.call(move |actor| {
        Box::pin(async move {
            let connection = actor
                .put_connection(w::Connection {
                    name: "Voice test".into(),
                    adapter: "voicevox".into(),
                    endpoint,
                    enabled: true,
                    kind: w::ProviderKind::Model.into(),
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
            speak_as(&mut companion, "3");
            actor.put_companion(companion).await?;
            activate_audio_device(actor, &["ene"]).await?;
            crate::voice::speech_queue(actor, "ene").await
        })
    })
    .await?
    .context("no speech queue")
}

/// A sentence the reply queue closed behind is the utterance's end.
///
/// The engine leaves the trailing silence only after a chunk that is not the
/// end of the utterance, so a last sentence that the queue did not follow must
/// be synthesized as the end: the listener hears no silence that should not be
/// there.
#[tokio::test]
async fn the_sentence_a_closed_queue_ends_on_is_synthesized_as_the_end() -> Result<()> {
    let bodies = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let router = recording_voicevox(Arc::clone(&bodies));
    let (fixture, base) = serve(router).await?;
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let mut audio = host
        .call(|actor| Box::pin(async { Ok(actor.audio.subscribe()) }))
        .await?;
    let queue = voicevox_speech_queue(&host, base).await?;
    queue.send("これが一文目のセンテンスです。".into()).await?;
    // The first sentence speaks while the reply is still streaming.
    let first = audible(&mut audio).await?;
    assert_eq!(first.0.pcm, [3, 0, 2, 0]);
    queue.send("これが二文目のセンテンスです。".into()).await?;
    // The queue closes before the sentence it just queued is dispatched.
    drop(queue);
    let ended = marker(&mut audio).await?;
    assert!(ended.end, "the utterance never reached its end");
    let bodies = std::mem::take(&mut *bodies.lock());
    assert_eq!(bodies.len(), 2, "each sentence is synthesized once");
    // The first sentence is followed by another, so the engine trims the
    // silence it would leave behind it.
    assert_eq!(bodies[0]["prePhonemeLength"], 0.01);
    assert_eq!(bodies[0]["postPhonemeLength"], 0.03);
    // The last one ends the utterance, so neither silence is overridden: the
    // engine's own trailing silence is the one the end of a reply needs.
    assert_eq!(bodies[1]["prePhonemeLength"], 0.5);
    assert_eq!(
        bodies[1]["postPhonemeLength"], 0.5,
        "the sentence the queue ended on was not synthesized as the end: {}",
        bodies[1]
    );
    host.shutdown.cancel();
    running.await?;
    fixture.abort();
    Ok(())
}

/// A reply whose last sentence was not the utterance's end is closed with
/// silence, so playback does not cut the reply off where the model stopped.
#[tokio::test]
async fn a_reply_that_ends_before_its_last_sentence_is_closed_with_silence() -> Result<()> {
    /// The silence playback adds: 120 ms of 16-bit mono samples at 24 kHz.
    const TAIL: usize = 5_760;
    let log = Arc::new(SpeechLog::default());
    let router = logged_speech(
        Arc::clone(&log),
        &[],
        Duration::ZERO,
        24_000,
        Duration::ZERO,
    );
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(base, &[Role::Synthesis]).await?;
    let queue = floor
        .host
        .call(|actor| Box::pin(crate::voice::speech_queue(actor, "ene")))
        .await?
        .context("no speech queue")?;
    queue.send("これが一文目のセンテンスです。".into()).await?;
    queue.send("これが二文目のセンテンスです。".into()).await?;
    // Both sentences were dispatched while the queue was still open, so neither
    // of them is the utterance's end.
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        while log.requests.load(Counting::Relaxed) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("the second sentence was never dispatched")?;
    drop(queue);
    let audio = &mut floor.audio;
    // The utterance's own audio opens the stream; the stop that closing the
    // previous one sent came before it.
    let (first, _first_at) = audible(audio).await?;
    let (spoken, ended) = tokio::time::timeout(ANSWER_TIMEOUT, async {
        let mut spoken = first.pcm;
        loop {
            let packet = audio.recv().await?.output;
            if packet.end || packet.stop {
                return Ok::<_, anyhow::Error>((spoken, packet));
            }
            spoken.extend(packet.pcm);
        }
    })
    .await??;
    assert!(ended.end, "the utterance never reached its end: {ended:?}");
    let silence = spoken.iter().rev().take_while(|byte| **byte == 0).count();
    assert!(
        silence >= TAIL,
        "only {silence} bytes of silence closed the utterance, not {TAIL}"
    );
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

// ---- Plugin speech: one streaming session, or one call per sentence. ----

/// The interpreter this platform provides, or `None` when the machine has no
/// Python for a scripted plugin child.
fn plugin_python() -> Option<&'static str> {
    let program = if cfg!(windows) { "python" } else { "python3" };
    let ready = std::process::Command::new(program)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    ready.then_some(program)
}

/// Writes a plugin whose `tts` provider is a scripted child, and answers the
/// log the child records every method it read in.
///
/// The child speaks one clause per `synthesize/text` and one sentence per
/// `synthesize`, each with audio of its own level, so the log and the device
/// together say which of the two the host used.
fn write_plugin_voice(
    root: &std::path::Path,
    python: &str,
    streaming: bool,
) -> Result<std::path::PathBuf> {
    /// Every method the child answers, and the audio of each clause.
    const CHILD: &str = r#"import base64, json, sys
log = open(sys.argv[1], "a")
opened = None
said = 0


def sentence():
    pcm = bytes([1, 0, 2, 0])
    head = b"RIFF" + (36 + len(pcm)).to_bytes(4, "little") + b"WAVEfmt "
    head += (16).to_bytes(4, "little") + (1).to_bytes(2, "little")
    head += (1).to_bytes(2, "little") + (24000).to_bytes(4, "little")
    head += (48000).to_bytes(4, "little") + (2).to_bytes(2, "little")
    head += (16).to_bytes(2, "little") + b"data"
    return head + len(pcm).to_bytes(4, "little") + pcm


for line in sys.stdin:
    message = json.loads(line)
    name = message.get("method")
    if name == "synthesize/open":
        opened = message["id"]
        log.write("open\n")
    elif name == "synthesize/text":
        said += 1
        level = 0x11 if said == 1 else 0x22
        log.write("text\n")
        print(json.dumps({"jsonrpc": "2.0", "method": "synthesize/audio",
            "params": {"request": opened,
                "pcm": base64.b64encode(bytes([level]) * 480).decode(),
                "rate": 24000}}), flush=True)
    elif name == "synthesize/end":
        log.write("end\n")
        print(json.dumps({"jsonrpc": "2.0", "id": opened, "result": {}}), flush=True)
    elif name == "$/cancelRequest":
        log.write("cancel\n")
    elif name == "synthesize":
        log.write("sentence\n")
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"],
            "result": {"audio": base64.b64encode(sentence()).decode()}}), flush=True)
    log.flush()
"#;
    let dir = root.join("plugins/acme");
    std::fs::create_dir_all(&dir)?;
    let log = dir.join("spoken.log");
    let manifest = serde_json::json!({
        "id": "acme",
        "name": "Acme",
        "providers": [{
            "id": "acme-tts",
            "name": "Acme speech",
            "kinds": ["tts"],
            "command": [python, "-u", "-c", CHILD, log.to_string_lossy()],
            "streaming_tts": streaming,
        }],
    });
    std::fs::write(dir.join("plugin.json"), serde_json::to_string(&manifest)?)?;
    Ok(log)
}

/// The methods the plugin's child has recorded, in order.
fn spoken_methods(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The methods the plugin's child records, once they satisfy `enough`.
async fn spoken_until(
    log: &std::path::Path,
    enough: impl Fn(&[String]) -> bool,
) -> Result<Vec<String>> {
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let methods = spoken_methods(log);
            if enough(&methods) {
                return methods;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the plugin recorded too little")
}

/// Enables the plugin, points the companion's synthesis role at it, and gives
/// the character the fixture voice.
async fn seed_plugin_voice(actor: &mut Actor, plugin: &str) -> Result<()> {
    crate::plugins::switch(actor, plugin.into(), true).await?;
    let connection = actor
        .put_connection(w::Connection {
            name: "fixture".into(),
            adapter: "plugin".into(),
            plugin_id: plugin.into(),
            provider: "acme-tts".into(),
            enabled: true,
            kind: w::ProviderKind::Model.into(),
            ..Default::default()
        })
        .await?;
    let mut companion = actor.companion("ene").await?;
    companion.models.push(w::ModelSelection {
        role: Role::Synthesis.into(),
        connection_id: connection.id,
        model: "fixture".into(),
        ..Default::default()
    });
    speak_as(&mut companion, "fixture-voice");
    actor.put_companion(companion).await?;
    Ok(())
}

/// The levels of the packets a device was sent, until the utterance ended.
async fn heard_plugin_speech(
    audio: &mut tokio::sync::broadcast::Receiver<crate::voice::AudioPacket>,
) -> Result<(Vec<u8>, w::AudioOutput)> {
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        let mut levels = Vec::new();
        loop {
            let packet = audio.recv().await?.output;
            if packet.end {
                return Ok::<_, anyhow::Error>((levels, packet));
            }
            // A stop before the first sample belongs to the companion that
            // spoke before; one after it says this utterance never finished.
            if packet.stop && !levels.is_empty() {
                return Err(anyhow::anyhow!("the utterance was stopped: {packet:?}"));
            }
            // A packet that joins another is ramped, so its first sample is
            // silenced; its own level is what says which clause it belongs to.
            let level = packet
                .pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| i16::from_le_bytes(*sample))
                .filter(|sample| *sample > 0)
                .max()
                .map_or(0, |sample| u8::try_from(sample >> 8).unwrap_or(u8::MAX));
            if level != 0 && levels.last() != Some(&level) {
                levels.push(level);
            }
        }
    })
    .await
    .context("the utterance did not end")?
}

/// Starts a host on the fixture plugin, speaks both sentences, and answers the
/// audio levels heard and the methods the child recorded.
async fn speak_through_plugin(
    root: &std::path::Path,
    log: &std::path::Path,
) -> Result<(Vec<u8>, w::AudioOutput, Vec<String>)> {
    let (host, actor) = start(root).await?;
    let (mut audio, queue) = host
        .call(|actor| {
            Box::pin(async move {
                seed_plugin_voice(actor, "acme").await?;
                activate_audio_device(actor, &["ene"]).await?;
                let audio = actor.audio.subscribe();
                let queue = crate::voice::speech_queue(actor, "ene")
                    .await?
                    .context("no speech queue")?;
                Ok::<_, anyhow::Error>((audio, queue))
            })
        })
        .await?;
    queue.send("これが一文目です。".into()).await?;
    queue.send("これが二文目です。".into()).await?;
    drop(queue);
    let (levels, ended) = heard_plugin_speech(&mut audio).await?;
    let methods = spoken_methods(log);
    host.shutdown.cancel();
    actor.await?;
    Ok((levels, ended, methods))
}

#[tokio::test]
async fn a_streaming_plugin_speaks_the_whole_utterance_through_one_session() -> Result<()> {
    let Some(python) = plugin_python() else {
        eprintln!("skipped: no Python interpreter for a scripted plugin child");
        return Ok(());
    };
    let root = tempfile::tempdir()?;
    let log = write_plugin_voice(root.path(), python, true)?;
    let (levels, ended, _) = speak_through_plugin(root.path(), &log).await?;
    assert!(ended.end, "the utterance never reached its end: {ended:?}");
    assert_eq!(levels, [0x11, 0x22], "the clauses played out of order");
    let methods = spoken_until(&log, |methods| methods.contains(&"end".to_owned())).await?;
    assert_eq!(
        methods.iter().filter(|method| *method == "text").count(),
        2,
        "every clause reached the session: {methods:?}"
    );
    assert!(
        !methods.contains(&"sentence".to_owned()),
        "a streaming provider was synthesized sentence by sentence: {methods:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_plugin_without_streaming_tts_is_synthesized_sentence_by_sentence() -> Result<()> {
    let Some(python) = plugin_python() else {
        eprintln!("skipped: no Python interpreter for a scripted plugin child");
        return Ok(());
    };
    let root = tempfile::tempdir()?;
    let log = write_plugin_voice(root.path(), python, false)?;
    let (_, ended, _) = speak_through_plugin(root.path(), &log).await?;
    assert!(ended.end, "the utterance never reached its end: {ended:?}");
    let methods = spoken_until(&log, |methods| {
        methods
            .iter()
            .filter(|method| *method == "sentence")
            .count()
            == 2
    })
    .await?;
    assert!(
        !methods.contains(&"open".to_owned()),
        "a provider without streaming_tts opened a session: {methods:?}"
    );
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "sentence")
            .count(),
        2,
        "each sentence is one call: {methods:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_stopped_streaming_session_cancels_its_open_request() -> Result<()> {
    let Some(python) = plugin_python() else {
        eprintln!("skipped: no Python interpreter for a scripted plugin child");
        return Ok(());
    };
    let root = tempfile::tempdir()?;
    let log = write_plugin_voice(root.path(), python, true)?;
    let (host, actor) = start(root.path()).await?;
    let (mut audio, queue) = host
        .call(|actor| {
            Box::pin(async move {
                seed_plugin_voice(actor, "acme").await?;
                activate_audio_device(actor, &["ene"]).await?;
                let audio = actor.audio.subscribe();
                let queue = crate::voice::speech_queue(actor, "ene")
                    .await?
                    .context("no speech queue")?;
                Ok::<_, anyhow::Error>((audio, queue))
            })
        })
        .await?;
    for sentence in [
        "これが一文目です。",
        "これが二文目です。",
        "これが三文目です。",
    ] {
        queue.send(sentence.into()).await?;
    }
    // A stop while the session is still open has to cancel the open request.
    audible(&mut audio).await?;
    host.call(|actor| {
        Box::pin(async move {
            crate::voice::stop_speech(actor, "ene");
            Ok::<_, anyhow::Error>(())
        })
    })
    .await?;
    let stopped = spoken_until(&log, |methods| methods.contains(&"cancel".to_owned())).await?;
    assert!(
        stopped.contains(&"open".to_owned()),
        "the session never opened: {stopped:?}"
    );
    drop(queue);
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

/// A fixture that hears `answers` in order and counts the dialogue requests a
/// turn makes.
async fn judged(
    answers: &[&str],
) -> Result<(
    Latency,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<std::io::Result<()>>,
)> {
    let (router, _script) = scripted_transcriptions(answers);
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
    Ok((floor, chat, fixture))
}

/// One short utterance on the test device, answered with its final transcript.
async fn said(voice: &VoiceClient, generation: u64) -> Result<w::Transcription> {
    let stream = voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(opened(generation)).await?;
    send.send(mic(vec![0; 8_000])).await?;
    send.send(ended()).await?;
    send.close_send();
    Ok(transcribed!(&mut receive, true))
}

/// The companion and utterance holding the floor.
async fn speaking(host: &Host) -> Result<Option<(String, String)>> {
    host.call(|actor| Box::pin(async move { Ok(actor.speech.floor.clone()) }))
        .await
}

#[tokio::test]
async fn a_backchannel_lets_the_companion_go_on_and_a_remark_stops_it() -> Result<()> {
    let (floor, chat, fixture) = judged(&["うん", "ちょっと待って"]).await?;
    floor
        .host
        .call(|actor| {
            Box::pin(async move {
                actor.speech.floor = Some(("ene".into(), "playing".into()));
                actor.sync_audio_route();
                Ok(())
            })
        })
        .await?;
    let backchannel = said(&floor.voice, floor.generation).await?;
    assert_eq!(backchannel.text, "うん");
    assert_eq!(backchannel.id, "", "a backchannel starts no turn");
    assert_eq!(
        speaking(&floor.host).await?,
        Some(("ene".into(), "playing".into())),
        "a backchannel leaves the companion speaking"
    );
    let remark = said(&floor.voice, floor.generation).await?;
    assert_eq!(remark.text, "ちょっと待って");
    assert_ne!(remark.id, "", "a remark is answered");
    assert_eq!(
        speaking(&floor.host).await?,
        None,
        "a remark stops the voice"
    );
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        while chat.load(Counting::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn a_backchannel_lets_a_reply_in_preparation_go_on_and_a_remark_replaces_it() -> Result<()> {
    let (floor, _chat, fixture) = judged(&["うん", "ちょっと待って"]).await?;
    let preparing = floor
        .host
        .call(|actor| {
            Box::pin(async move {
                let cancel = actor.host.shutdown.child_token();
                actor.conversations.turns.insert(
                    "ene".into(),
                    crate::actor::Turn {
                        id: "preparing".into(),
                        cancel: cancel.clone(),
                        partial_text: String::new(),
                    },
                );
                Ok(cancel)
            })
        })
        .await?;
    let backchannel = said(&floor.voice, floor.generation).await?;
    assert_eq!(backchannel.id, "", "a backchannel starts no turn");
    assert!(
        !preparing.is_cancelled(),
        "a backchannel lets the reply go on"
    );
    let remark = said(&floor.voice, floor.generation).await?;
    assert_ne!(remark.id, "", "a remark is answered");
    assert!(preparing.is_cancelled(), "a remark replaces the reply");
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn an_utterance_from_a_stale_connection_is_refused() -> Result<()> {
    let (floor, chat, fixture) = judged(&["ちょっと待って"]).await?;
    let stream = floor.voice.input().await?;
    let (mut send, mut receive) = stream.into_split();
    send.send(opened(floor.generation + 1)).await?;
    send.send(mic(vec![0; 8_000])).await?;
    send.send(ended()).await?;
    send.close_send();
    let answer =
        tokio::time::timeout(ANSWER_TIMEOUT, receive.message::<w::Transcription>()).await?;
    assert!(
        answer.is_err(),
        "a stale generation is refused: {:?}",
        answer.map(|m| m.map(|m| m.to_owned_message()))
    );
    assert_eq!(chat.load(Counting::Relaxed), 0);
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn a_voice_that_has_not_started_waits_while_the_speaker_talks() -> Result<()> {
    let sentence = "お待たせしました。";
    let log = Arc::new(SpeechLog::default());
    let router = logged_speech(
        Arc::clone(&log),
        &[sentence],
        Duration::ZERO,
        4_800,
        Duration::ZERO,
    );
    let (fixture, base) = serve(router).await?;
    let mut floor = latency(base, &[Role::Synthesis]).await?;
    let listening = crate::voice::Listening::start(&floor.host, "test-audio".into()).await?;
    let queue = floor
        .host
        .call(|actor| Box::pin(crate::voice::speech_queue(actor, "ene")))
        .await?
        .context("no speech queue")?;
    queue.send(sentence.into()).await?;
    drop(queue);
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        while log.requests.load(Counting::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    let early = tokio::time::timeout(Duration::from_millis(400), audible(&mut floor.audio)).await;
    assert!(
        early.is_err(),
        "the voice is synthesized but holds its first audio while the speaker talks"
    );
    drop(listening);
    audible(&mut floor.audio).await?;
    floor.host.shutdown.cancel();
    floor.running.await?;
    fixture.abort();
    Ok(())
}
