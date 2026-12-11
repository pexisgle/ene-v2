//! An objective benchmark of the host's speech output against the real engine.
//!
//! The dialogue model is a fixture that streams a long Japanese reply, and the
//! host speaks it through the VOICEVOX Engine already running at
//! `ENE_TEST_VOICEVOX_ENDPOINT`. The test records when every packet of the
//! published `VoiceService` output arrived and what it carried, so its report
//! describes what a client on the other end of the wire would have heard: when
//! the first audio came, whether its playback ever ran dry, and whether the
//! joins between the host's packets ask the device for a click.
//!
//! It is ignored by default because it needs that engine, and it asserts only
//! what a benchmark may assume - that speech arrived and that the utterance
//! ended. The numbers are the point, so they are printed on one line prefixed
//! `BENCH_JSON`. Set `ENE_BENCH_WAV` to keep the audio itself as a 24 kHz mono
//! 16-bit WAV.

use super::*;

use std::time::{Duration, Instant};

/// The rate the host publishes speech at, and the rate this benchmark counts
/// samples at.
const WIRE_RATE: u32 = 24_000;

/// The reply the fixture model streams: six sentences, one of them a single
/// clause of more than sixty characters with no punctuation at all, which is
/// the case that leaves the chunker nothing natural to cut at.
const REPLY: &str = "おはようございます、今日もいい天気ですね。\
昨日の会議で決まったことをまとめておきました。\
まず最初にお伝えしておきたいのはこの計画にはまだ検討すべき課題がいくつも残っているという点でして来週までに整理する必要があります\
そのうえで来月の予定を一緒に確認していきましょう。\
必要な資料はすでに共有フォルダに置いてあります。\
何か気になることがあればいつでも声をかけてください。";

/// How many characters one streamed delta carries.
const DELTA_CHARS: usize = 3;

/// How long the fixture waits between two deltas.
const DELTA_GAP: Duration = Duration::from_millis(30);

/// How long the benchmark waits for the utterance to end before it gives up.
const UTTERANCE_TIMEOUT: Duration = Duration::from_secs(120);

/// An under-run shorter than this is packet jitter on a loopback socket, not a
/// gap the listener hears, so it does not open a starvation episode.
const STARVATION_MIN: Duration = Duration::from_millis(5);

/// A sample-to-sample step larger than this is a click candidate: a quarter of
/// the i16 range, asked of the device within one sample.
const CLICK_UNITS: u32 = 8_000;

/// Samples at or below this magnitude are the stream's silence floor.
const SILENCE_UNITS: u16 = 16;

/// The voice client this benchmark drives through the real Connect API.
type VoiceClient = w::VoiceServiceClient<connectrpc::client::HttpClient>;

/// `duration` in whole milliseconds, which is the report's unit.
fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Registers the audio fixture device and activates each companion on it.
/// Returns the generation of the last activation.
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

/// The SSE stream the fixture model answers with: `reply` in deltas of
/// [`DELTA_CHARS`] characters, `gap` apart, closed by a stop chunk and
/// `[DONE]`.
fn bench_sse(reply: &str, gap: Duration) -> axum::body::Body {
    let mut events: Vec<String> = reply
        .chars()
        .collect::<Vec<_>>()
        .chunks(DELTA_CHARS)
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

/// The fixture dialogue model: an OpenAI-compatible chat completion that
/// streams [`REPLY`].
fn bench_router(reply: &str) -> axum::Router {
    let reply = reply.to_owned();
    axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let reply = reply.clone();
            async move {
                (
                    [("content-type", "text/event-stream")],
                    bench_sse(&reply, DELTA_GAP),
                )
            }
        }),
    )
}

/// A host that speaks through the real engine and answers through the fixture.
struct Bench {
    host: Host,
    running: tokio::task::JoinHandle<()>,
    voice: VoiceClient,
    generation: u64,
    _root: tempfile::TempDir,
    _server: tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
    _fixture: tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
}

/// Boots a host that speaks through the engine at `engine` and answers through
/// `dialogue`, activates the audio device and subscribes to what it publishes.
async fn boot(engine: String, dialogue: axum::Router) -> Result<Bench> {
    let root = tempfile::tempdir()?;
    let (fixture, base) = serve(dialogue).await?;
    let (host, running) = start(root.path()).await?;
    let (generation, engine_id) = host
        .call(move |actor| {
            Box::pin(async move {
                let model = actor
                    .put_connection(w::ConnectionChange {
                        connection: Some(w::Connection {
                            name: "Bench dialogue".into(),
                            adapter: "openai-compatible".into(),
                            endpoint: format!("{base}/v1"),
                            enabled: true,
                            kind: w::ProviderKind::Model.into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                let voice = actor
                    .put_connection(w::ConnectionChange {
                        connection: Some(w::Connection {
                            name: "Bench voice".into(),
                            adapter: "voicevox".into(),
                            endpoint: engine,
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
                    role: Role::Dialogue.into(),
                    model: "fixture".into(),
                    connection_id: model.id.clone(),
                    ..Default::default()
                });
                companion.models.push(w::ModelSelection {
                    role: Role::Synthesis.into(),
                    model: "3".into(),
                    connection_id: voice.id.clone(),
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
                Ok((generation, voice.id))
            })
        })
        .await?;
    let (rpc, server) = crate::server::test_endpoint(host.clone()).await?;
    let (http, config) = w::connect(&rpc, "test-token")?;
    // Asking the engine for its voices proves it answers before a turn starts.
    let voices = w::SettingsServiceClient::new(http.clone(), config.clone())
        .models(w::ModelListRequest {
            id: engine_id,
            role: Role::Synthesis.into(),
            ..Default::default()
        })
        .await?
        .into_owned();
    anyhow::ensure!(
        voices.ids.iter().any(|id| id.starts_with("3:")),
        "the engine does not advertise speaker 3"
    );
    Ok(Bench {
        host,
        running,
        voice: w::VoiceServiceClient::new(http, config),
        generation,
        _root: root,
        _server: server,
        _fixture: tokio_util::task::AbortOnDropHandle::new(fixture),
    })
}

/// One packet of published audio and when its client received it.
struct Arrival {
    at: Instant,
    pcm: Vec<u8>,
    rate: u32,
    end: bool,
}

impl Arrival {
    /// Whether the packet carries a sample a listener could hear.
    fn audible(&self) -> bool {
        self.pcm
            .as_chunks::<2>()
            .0
            .iter()
            .any(|sample| i16::from_le_bytes(*sample) != 0)
    }
}

/// How long the audio of `pcm` plays for.
fn duration(pcm: &[u8]) -> Duration {
    let samples = u64::try_from(pcm.len() / 2).unwrap_or(u64::MAX);
    Duration::from_micros(samples * 1_000_000 / u64::from(WIRE_RATE))
}

/// The playback cursor of a client that starts playing when the first audio it
/// hears arrives, and then plays in real time.
struct Playback {
    cursor: Option<Instant>,
    /// The deepest under-run of the episode the last packet belonged to.
    episode: Duration,
    /// The episodes that closed.
    episodes: usize,
    /// The deepest under-run of the whole stream.
    max: Duration,
}

impl Playback {
    /// Plays one packet that arrived at `at` and carries `duration` of audio.
    fn play(&mut self, at: Instant, duration: Duration) {
        let (start, late) = match self.cursor {
            Some(cursor) => (cursor.max(at), at.saturating_duration_since(cursor)),
            None => (at, Duration::ZERO),
        };
        if late > Duration::ZERO {
            self.episode = self.episode.max(late);
            self.max = self.max.max(late);
        } else if self.episode >= STARVATION_MIN {
            self.episodes += 1;
            self.episode = Duration::ZERO;
        }
        self.cursor = Some(start + duration);
    }

    /// The episodes the stream held, the one it ends in included.
    fn counted(&self) -> usize {
        self.episodes + usize::from(self.episode >= STARVATION_MIN)
    }
}

/// The largest sample-to-sample step of `pcm`, and how many steps are click
/// candidates.
fn jumps(pcm: &[u8]) -> (u32, usize) {
    let mut max = 0;
    let mut clicks = 0;
    let mut previous: Option<i16> = None;
    for sample in pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s))
    {
        if let Some(previous) = previous {
            let jump = i32::from(sample).abs_diff(i32::from(previous));
            max = max.max(jump);
            clicks += usize::from(jump > CLICK_UNITS);
        }
        previous = Some(sample);
    }
    (max, clicks)
}

/// How many samples at the end of `pcm` sit at its silence floor.
fn trailing_silence(pcm: &[u8]) -> usize {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample))
        .rev()
        .take_while(|sample| sample.unsigned_abs() <= SILENCE_UNITS)
        .count()
}

/// The report the utterance `arrivals` recorded relative to `send` earns, and
/// the audio it carried.
fn summarize(send: Instant, arrivals: &[Arrival]) -> Result<(serde_json::Value, Vec<u8>)> {
    let mut pcm = Vec::new();
    let mut playback = Playback {
        cursor: None,
        episode: Duration::ZERO,
        episodes: 0,
        max: Duration::ZERO,
    };
    let mut first_audio: Option<Instant> = None;
    let mut rate = 0;
    for arrival in arrivals {
        pcm.extend_from_slice(&arrival.pcm);
        if rate == 0 && arrival.rate != 0 {
            rate = arrival.rate;
        }
        // The client starts playing when the first audio it can hear arrives,
        // so the silence before it never reaches the device.
        if first_audio.is_none() && !arrival.audible() {
            continue;
        }
        if first_audio.is_none() {
            first_audio = Some(arrival.at);
        }
        playback.play(arrival.at, duration(&arrival.pcm));
    }
    let first_audio = first_audio.context("the host published no audible packet")?;
    let ended = arrivals.last().map_or(send, |arrival| arrival.at);
    let samples = u64::try_from(pcm.len() / 2).unwrap_or(u64::MAX);
    let (max_jump, clicks) = jumps(&pcm);
    let silence = u64::try_from(trailing_silence(&pcm)).unwrap_or(u64::MAX);
    let report = serde_json::json!({
        "first_audio_ms": ms(first_audio.duration_since(send)),
        "total_audio_ms": samples * 1_000 / u64::from(WIRE_RATE),
        "wall_ms": ms(ended.duration_since(send)),
        "packets": arrivals.len(),
        "max_starvation_ms": ms(playback.max),
        "starvation_events": playback.counted(),
        "max_jump": max_jump,
        "jumps_over_8000": clicks,
        "tail_silence_ms": silence * 1_000 / u64::from(WIRE_RATE),
        "wire_rate": rate,
    });
    Ok((report, pcm))
}

/// Writes `pcm` to the WAV path `ENE_BENCH_WAV` names, when it names one.
fn write_wav(pcm: &[u8]) -> Result<()> {
    let Ok(path) = std::env::var("ENE_BENCH_WAV") else {
        return Ok(());
    };
    if path.is_empty() {
        return Ok(());
    }
    let path = std::path::PathBuf::from(path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::write(
        &path,
        crate::voice::wav::encode_wav(WIRE_RATE, pcm)?,
    )?)
}

#[tokio::test]
#[ignore = "requires a running VOICEVOX Engine"]
async fn real_voicevox_reply_bench() -> Result<()> {
    let engine = std::env::var("ENE_TEST_VOICEVOX_ENDPOINT")?;
    let bench = boot(engine, bench_router(REPLY)).await?;
    let mut events = bench
        .voice
        .output(w::AudioSubscription {
            device_id: "test-audio".into(),
            generation: bench.generation,
            ..Default::default()
        })
        .await?;
    // One typed message, the way a client sends one, is the whole input.
    let send = Instant::now();
    bench
        .host
        .call(|actor| {
            Box::pin(actor.send(w::SendRequest {
                companion_id: "ene".into(),
                text: "今日の予定を教えて".into(),
                ..Default::default()
            }))
        })
        .await?;
    let mut arrivals: Vec<Arrival> = Vec::new();
    tokio::time::timeout(UTTERANCE_TIMEOUT, async {
        while let Some(packet) = events.message::<w::AudioOutput>().await? {
            let packet = packet.to_owned_message();
            let end = packet.end;
            arrivals.push(Arrival {
                at: Instant::now(),
                pcm: packet.pcm,
                rate: packet.sample_rate,
                end,
            });
            if end {
                break;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let (report, pcm) = summarize(send, &arrivals)?;
    println!("BENCH_JSON {report}");
    write_wav(&pcm)?;
    // A benchmark asserts only what it may assume of a working pipeline.
    anyhow::ensure!(
        arrivals.iter().any(Arrival::audible),
        "the real engine published no speech"
    );
    anyhow::ensure!(
        arrivals.last().is_some_and(|arrival| arrival.end),
        "the utterance never ended"
    );
    bench.host.shutdown.cancel();
    bench.running.await?;
    Ok(())
}
