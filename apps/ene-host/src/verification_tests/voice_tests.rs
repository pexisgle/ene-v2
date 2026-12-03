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

/// Publishes the voice fixture, gives the character its fixture voice, and selects
/// the synthesis and transcription models.
async fn seed_voice_provider(actor: &mut Actor, endpoint: String) -> Result<()> {
    let mut character = actor.snapshot().await?.characters.remove(0);
    character.voice = "fixture-voice".into();
    actor
        .put_character(w::CharacterChange {
            mutation: mutation("voice-character", character.revision),
            character: Some(character).into(),
            ..Default::default()
        })
        .await?;
    seed_models(
        actor,
        endpoint,
        &[Role::Synthesis, Role::Transcription],
        None,
    )
    .await?;
    Ok(())
}

/// Registers the audio fixture device and activates each companion on it. Returns
/// the generation of the last activation.
async fn activate_audio_device(
    actor: &mut Actor,
    device_key: &str,
    activations: &[(&str, &str)],
) -> Result<u64> {
    crate::device::register_device(
        actor,
        w::DeviceChange {
            mutation: mutation(device_key, 0),
            device: Some(w::Device {
                id: "test-audio".into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
    )
    .await?;
    let mut generation = 0;
    for (companion, key) in activations {
        generation = crate::device::activate(
            actor,
            w::ActivationRequest {
                companion_id: (*companion).into(),
                mutation: mutation(key, 0),
                device_id: "test-audio".into(),
                ..Default::default()
            },
        )
        .await?
        .generation;
    }
    Ok(generation)
}

fn mic_capture(request_key: &str, generation: u64) -> crate::voice::AudioCapture {
    crate::voice::AudioCapture {
        device: "test-audio".into(),
        generation,
        rate: 16_000,
        pcm: vec![1, 0, 2, 0],
        request_key: request_key.into(),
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
                let generation =
                    activate_audio_device(actor, "voice-device", &[("ene", "voice-activate")])
                        .await?;
                Ok((generation, actor.audio.subscribe()))
            })
        })
        .await?;
    let input =
        crate::voice::transcribe_capture(&host, mic_capture("test-mic", generation)).await?;
    assert_eq!(input.text, "The microphone fixture");
    assert_ne!(input.id, "");
    assert!(
        crate::voice::transcribe_capture(&host, mic_capture("stale-mic", generation + 1))
            .await
            .is_err()
    );
    host.call(|actor| {
        Box::pin(crate::voice::speak(
            actor,
            w::SpeakRequest {
                mutation: mutation("voice-speak", 0),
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
            mutation: mutation("floor-second", 0),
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
async fn the_speech_floor_serializes_companions_and_reports_completion() -> Result<()> {
    use std::time::Duration;

    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (mut events, _audio, _first) = host
        .call(|actor| {
            Box::pin(async move {
                seed_speech_floor(actor).await?;
                activate_audio_device(
                    actor,
                    "floor-device",
                    &[
                        ("ene", "floor-activate-first"),
                        ("ken", "floor-activate-second"),
                    ],
                )
                .await?;
                let audio = actor.audio.subscribe();
                let events = actor.events.subscribe();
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
                Ok((events, audio, first))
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
    let Some((companion, utterance)) = floor else {
        anyhow::bail!("the second companion never took the floor");
    };
    assert_eq!(companion, "ken");
    assert!(!stopped, "the previous companion must stop speaking");
    drop(queue);
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await?.payload {
                Some(Payload::SpeechCompleted(done)) => return Ok::<_, anyhow::Error>(done),
                _ => continue,
            }
        }
    })
    .await??;
    assert_eq!(completed.companion_id, "ken");
    assert_eq!(completed.utterance_id, utterance);
    let floor = host
        .call(|actor| Box::pin(async move { Ok(actor.speech.floor.clone()) }))
        .await?;
    assert!(floor.is_none(), "a finished utterance releases the floor");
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

async fn install_voicevox(host: &Host, root: &std::path::Path, endpoint: &str) -> Result<()> {
    let package = root.join("voicevox-test");
    std::fs::create_dir(&package)?;
    let manifest = serde_json::json!({
        "contract_version": ene_plugin::CONTRACT_VERSION, "id": "voicevox-test", "name": "Voice test", "version":"1.0.0",
        "entrypoints": [{"id":"tts","target":"host","file":"provider.wasm","provides":["tts"],"uses":["http"],
            "provider":{"id":"voicevox-test","auth":{"type":"none"},"destinations":[endpoint]}}]
    });
    std::fs::write(
        package.join("manifest.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../plugins/bundled/voicevox/provider.wasm"
        ),
        package.join("provider.wasm"),
    )?;
    crate::plugins::put_plugin(
        host.clone(),
        w::PluginChange {
            mutation: mutation("install-voicevox", 0),
            plugin: Some(w::Plugin {
                path: package.to_string_lossy().into_owned(),
                enabled: true,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

async fn voicevox_device(
    root: &std::path::Path,
    endpoint: String,
) -> Result<(Host, tokio::task::JoinHandle<()>, VoiceDevice)> {
    let (host, actor) = start(root).await?;
    install_voicevox(&host, root, &endpoint).await?;
    let (generation, id) = host
        .call(move |actor| {
            Box::pin(async move {
                let connection = actor
                    .put_connection(w::ConnectionChange {
                        mutation: mutation("voicevox-connection", 0),
                        connection: Some(w::Connection {
                            name: "Voice test".into(),
                            plugin_id: "voicevox-test".into(),
                            entrypoint: "tts".into(),
                            endpoint,
                            enabled: true,
                            kind: w::ProviderKind::Plugin.into(),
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
                        mutation: mutation("voicevox-companion", companion.revision),
                        companion: Some(companion).into(),
                        ..Default::default()
                    })
                    .await?;
                let generation = activate_audio_device(
                    actor,
                    "voicevox-device",
                    &[("ene", "voicevox-activate")],
                )
                .await?;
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
            mutation: mutation("voicevox-speak", 0),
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
async fn voicevox_audio_reaches_the_device_while_the_engine_is_still_synthesizing() -> Result<()> {
    use axum::{
        Json, Router,
        body::{Body, Bytes},
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use std::{sync::Arc, time::Duration};
    struct Disconnected(Arc<tokio::sync::Notify>);
    impl Drop for Disconnected {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    let disconnected = Arc::new(tokio::sync::Notify::new());
    let signal = disconnected.clone();
    let tail = Arc::new(tokio::sync::Notify::new());
    let gate = tail.clone();
    let routes = Router::new()
        .route(
            "/speakers",
            get(|| async { Json(json!([{"name":"speaker","styles":[{"id":3,"name":"normal"}]}])) }),
        )
        .route(
            "/engine_manifest",
            get(|| async { Json(json!({"supported_features":{"streaming_synthesis":true}})) }),
        )
        .route("/audio_query", post(|| async { Json(json!({})) }))
        .route(
            "/streaming_synthesis",
            post(move |Json(query): Json<Value>| {
                let signal = signal.clone();
                let gate = gate.clone();
                async move {
                    assert_eq!(query["outputStereo"], false);
                    let wave = ene_rpc::pcm::encode_wav(24_000, &[3, 0, 2, 0]).unwrap();
                    let body = async_stream::stream! {
                        let _disconnected = Disconnected(signal);
                        // One WAV, with even its header split across network writes.
                        yield Ok::<_,std::io::Error>(Bytes::copy_from_slice(&wave[..20]));
                        yield Ok(Bytes::copy_from_slice(&wave[20..46]));
                        gate.notified().await;
                        yield Ok(Bytes::copy_from_slice(&wave[46..]));
                    };
                    Body::from_stream(body)
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let _fixture = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, routes).await
    }));
    let root = tempfile::tempdir()?;
    let (host, actor, mut audio) = voicevox_device(root.path(), endpoint).await?;
    let first = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let packet = audio.recv().await?;
            if !packet.pcm.is_empty() {
                break Ok::<_, anyhow::Error>(packet);
            }
        }
    })
    .await??;
    assert_eq!(first.pcm, [3, 0]);
    tail.notify_one();
    let last = tokio::time::timeout(Duration::from_secs(5), audio.recv()).await??;
    assert_eq!(last.pcm, [2, 0]);
    assert_eq!(last.utterance_id, first.utterance_id);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), audio.recv())
            .await??
            .end
    );
    disconnected.notified().await;
    host.call(|actor| {
        Box::pin(async move {
            crate::voice::speak(
                actor,
                w::SpeakRequest {
                    mutation: mutation("interrupt-voicevox", 0),
                    companion_id: "ene".into(),
                    text: "こんにちは".into(),
                    ..Default::default()
                },
            )
            .await
        })
    })
    .await?;
    let interrupted = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let packet = audio.recv().await?;
            if !packet.pcm.is_empty() {
                break Ok::<_, anyhow::Error>(packet.utterance_id);
            }
        }
    })
    .await??;
    host.call(|actor| {
        Box::pin(async move {
            crate::voice::stop_speech(actor, "ene");
            Ok(())
        })
    })
    .await?;
    let stopped = tokio::time::timeout(Duration::from_secs(5), audio.recv()).await??;
    assert!(stopped.stop);
    assert_eq!(stopped.utterance_id, interrupted);
    // The engine still withholds the tail. Cancellation closes its body anyway.
    tokio::time::timeout(Duration::from_secs(5), disconnected.notified()).await?;
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a running VOICEVOX Engine"]
async fn installed_voicevox_engine_speaks_using_the_bundled_wasm() -> Result<()> {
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
