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
    let connection = actor
        .put_connection(w::ConnectionChange {
            mutation: mutation("voice-provider", 0),
            connection: Some(w::Connection {
                name: "voice fixture".into(),
                endpoint,
                enabled: true,
                kind: w::ProviderKind::OpenaiCompatible.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    let mut companion = actor.companion("ene").await?;
    let mut character = actor.snapshot().await?.characters.remove(0);
    character.voice = "fixture-voice".into();
    actor
        .put_character(w::CharacterChange {
            mutation: mutation("voice-character", character.revision),
            character: Some(character).into(),
            ..Default::default()
        })
        .await?;
    companion.models.extend(
        [
            w::model_selection::Role::Synthesis,
            w::model_selection::Role::Transcription,
        ]
        .map(|role| w::ModelSelection {
            role: role.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
            ..Default::default()
        }),
    );
    actor
        .put_companion(w::CompanionChange {
            mutation: mutation("voice-companion", companion.revision),
            companion: Some(companion).into(),
            ..Default::default()
        })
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

fn synthesis_model(connection_id: String) -> w::ModelSelection {
    w::ModelSelection {
        role: w::model_selection::Role::Synthesis.into(),
        connection_id,
        model: "fixture".into(),
        ..Default::default()
    }
}

/// Publishes the unreachable synthesis fixture and gives both companions a voice.
async fn seed_speech_floor(actor: &mut Actor) -> Result<()> {
    let connection = actor
        .put_connection(w::ConnectionChange {
            mutation: mutation("floor-provider", 0),
            connection: Some(w::Connection {
                name: "floor fixture".into(),
                endpoint: "http://127.0.0.1:9/v1".into(),
                enabled: true,
                kind: w::ProviderKind::OpenaiCompatible.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    let mut first = actor.companion("ene").await?;
    first.models.push(synthesis_model(connection.id.clone()));
    actor
        .put_companion(w::CompanionChange {
            mutation: mutation("floor-first", first.revision),
            companion: Some(first).into(),
            ..Default::default()
        })
        .await?;
    actor
        .put_companion(w::CompanionChange {
            mutation: mutation("floor-second", 0),
            companion: Some(w::Companion {
                id: "ken".into(),
                character_id: "ene".into(),
                name: "ケン".into(),
                models: vec![synthesis_model(connection.id)],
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
                        .speech_floor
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
                    actor.speech_floor.clone(),
                    actor.speech.contains_key("ene"),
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
        .call(|actor| Box::pin(async move { Ok(actor.speech_floor.clone()) }))
        .await?;
    assert!(floor.is_none(), "a finished utterance releases the floor");
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}
