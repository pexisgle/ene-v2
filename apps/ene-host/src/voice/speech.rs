//! Streaming synthesis: queued sentences converted and paced to the device.
//!
//! The actor holds the speech floor while this job runs, so a cancelled floor
//! stops the stream without waiting for the engine to answer.
//!
//! Sentences are synthesized ahead of the one that is playing, so a sentence
//! that takes the engine longer than its predecessor plays leaves no gap, and
//! the first burst of an utterance leaves without a single sleep: the client
//! buffers it, and this side only has to keep that buffer fed.

use super::{AudioPacket, Tuning, WIRE_RATE, synthesis, voicevox::SynthHints};
use crate::{
    actor::Host,
    model::{Model, Models, truncate},
};
use ene_rpc as w;
use ene_rpc::pcm::{StreamingResampler, decode, encode};
use futures_util::StreamExt;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// How many sentences may be synthesized ahead of the one being played.
const PREFETCH_DEPTH: usize = 3;
/// The bytes of one audio packet: about 85 ms at 24 kHz, 16-bit mono.
const PACKET_BYTES: usize = 4096;
/// The pieces one sentence waits in before its playback starts.
const PARTS_DEPTH: usize = 4;
/// How far ahead of playback the device is fed before this side waits.
const LEAD: Duration = Duration::from_millis(1500);

/// One sentence's samples as the engine produces them.
type Parts = mpsc::Receiver<anyhow::Result<(Vec<u8>, u32)>>;

/// One utterance's streaming state: the device it plays on, the utterance it
/// reports, and the tuning its engine reads.
#[derive(Clone)]
pub(crate) struct Utterance {
    pub(super) host: Host,
    pub(super) db: sqlx::SqlitePool,
    pub(super) device_id: String,
    pub(super) generation: u64,
    pub(super) companion_id: String,
    pub(super) utterance_id: String,
    pub(super) voice: String,
    pub(super) tuning: Tuning,
    /// The engine, when the turn resolved it before this utterance started.
    pub(super) model: Option<Model>,
    pub(super) adapter: Option<&'static str>,
    /// Raised when the engine answered from the phrase cache.
    pub(super) cache_hit: Arc<AtomicBool>,
    pub(super) trace: Option<Arc<parking_lot::Mutex<super::latency::TurnTrace>>>,
    pub(super) cancel: CancellationToken,
}

impl Utterance {
    /// Publishes samples and stream boundaries only while this utterance owns this device.
    ///
    /// The route the actor publishes already answers both questions, so no
    /// packet waits for the actor to confirm it.
    fn send(&self, output: w::AudioOutput) -> bool {
        let holds_floor = self.host.audio_route.borrow().holds_floor(
            &self.companion_id,
            &self.utterance_id,
            &self.device_id,
            self.generation,
        );
        if !holds_floor {
            return false;
        }
        let packet = AudioPacket {
            device_id: self.device_id.clone(),
            output: w::AudioOutput {
                utterance_id: self.utterance_id.clone(),
                companion_id: self.companion_id.clone(),
                generation: self.generation,
                ..output
            },
        };
        self.host.audio.send(packet).is_ok()
    }
}

/// The engine one utterance speaks through.
struct Engine {
    model: Arc<Model>,
    tuning: Tuning,
    adapter: &'static str,
}

impl Engine {
    /// The name a trace reports this engine by.
    fn adapter(&self) -> &'static str {
        self.adapter
    }
}

/// Synthesizes queued sentences and streams their PCM to the active device.
pub(super) async fn speak_sentences(
    models: Models,
    selection: w::ModelSelection,
    connection: w::Connection,
    utterance: Utterance,
    mut queue: mpsc::Receiver<String>,
) {
    let completed = stream_sentences(models, selection, connection, &utterance, &mut queue).await;
    if !completed && !utterance.cancel.is_cancelled() {
        let _stopped = utterance.send(w::AudioOutput {
            stop: true,
            ..Default::default()
        });
    }
    close(&utterance).await;
}

async fn stream_sentences(
    models: Models,
    selection: w::ModelSelection,
    connection: w::Connection,
    utterance: &Utterance,
    queue: &mut mpsc::Receiver<String>,
) -> bool {
    let Some(engine) = resolve_engine(models, selection, connection, utterance).await else {
        return false;
    };
    // Synthesis and playback run side by side: the producer only ever gets
    // `PREFETCH_DEPTH` sentences ahead of the consumer.
    let (handoff, played) = mpsc::channel::<Parts>(PREFETCH_DEPTH);
    let (spoken, played) = futures_util::future::join(
        produce(&engine, utterance, queue, handoff),
        play(played, utterance, engine.adapter()),
    )
    .await;
    if !played.unwrap_or(false) || utterance.cancel.is_cancelled() {
        return false;
    }
    if spoken {
        let _ended = utterance.send(w::AudioOutput {
            sample_rate: WIRE_RATE,
            end: true,
            ..Default::default()
        });
    }
    true
}

/// Resolves the engine a sentence is synthesized with.
///
/// A turn that prepared its engine skips the plugin hook and the model lookup,
/// because both already happened before the utterance started.
async fn resolve_engine(
    models: Models,
    selection: w::ModelSelection,
    connection: w::Connection,
    utterance: &Utterance,
) -> Option<Engine> {
    let cancel = &utterance.cancel;
    let mut tuning = utterance.tuning.clone();
    let model = match &utterance.model {
        Some(model) => model.clone(),
        None => {
            let speed = crate::plugins::before_speech(
                &utterance.db,
                &models.state,
                &utterance.companion_id,
            )
            .await;
            if let Some(speed) = speed {
                tuning = tuning.with_speed(speed);
            }
            tokio::select! {
                () = cancel.cancelled() => return None,
                model = models.model(selection, connection) => model.ok()?,
            }
        }
    };
    let adapter = utterance
        .adapter
        .unwrap_or_else(|| super::adapter_of(&model));
    Some(Engine {
        model: Arc::new(model),
        tuning,
        adapter,
    })
}

/// Hands the queued sentences to the engine, in the order they arrived.
///
/// Each sentence is synthesized by a task of its own, so the sentence that is
/// playing never holds up the one after it. `true` means at least one sentence
/// was spoken.
async fn produce(
    engine: &Engine,
    utterance: &Utterance,
    queue: &mut mpsc::Receiver<String>,
    handoff: mpsc::Sender<Parts>,
) -> bool {
    let cancel = &utterance.cancel;
    let mut spoken = false;
    let mut index = 0;
    loop {
        let sentence = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            sentence = queue.recv() => sentence,
        };
        let Some(sentence) = sentence else { break };
        // Only the first sentence of an utterance needs the engine's leading
        // silence, and only the last keeps its trailing silence.
        let hints = SynthHints {
            first_chunk: index == 0,
            final_chunk: false,
        };
        index += 1;
        let (sender, parts) = mpsc::channel(PARTS_DEPTH);
        tokio::spawn(render(
            Arc::clone(&engine.model),
            utterance.clone(),
            engine.tuning.clone(),
            sentence,
            hints,
            sender,
        ));
        if handoff.send(parts).await.is_err() {
            break;
        }
        spoken = true;
    }
    spoken
}

/// Synthesizes one sentence into the pieces playback reads.
async fn render(
    model: Arc<Model>,
    utterance: Utterance,
    tuning: Tuning,
    sentence: String,
    hints: SynthHints,
    sender: mpsc::Sender<anyhow::Result<(Vec<u8>, u32)>>,
) {
    if let Err(error) = collect(&model, &utterance, &tuning, &sentence, hints, &sender).await {
        let _closed = sender.send(Err(error)).await;
    }
}

/// Reads one sentence's samples off the engine and passes them on as they come.
async fn collect(
    model: &Model,
    utterance: &Utterance,
    tuning: &Tuning,
    sentence: &str,
    hints: SynthHints,
    sender: &mpsc::Sender<anyhow::Result<(Vec<u8>, u32)>>,
) -> anyhow::Result<()> {
    let cancel = &utterance.cancel;
    let stream = synthesis::samples(
        model,
        truncate(sentence, 4096),
        synthesis::SpeechParams {
            voice: &utterance.voice,
            tuning,
            hints,
            cache_hit: Some(&utterance.cache_hit),
        },
        cancel,
    );
    tokio::pin!(stream);
    let mut received = 0;
    loop {
        let part = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            part = stream.next() => part,
        };
        let Some(part) = part else { return Ok(()) };
        let (pcm, rate) = part?;
        received += pcm.len();
        anyhow::ensure!(
            received <= synthesis::MAX_AUDIO
                && pcm.len().is_multiple_of(2)
                && (8000..=192_000).contains(&rate),
            "invalid speech audio"
        );
        if sender.send(Ok((pcm, rate))).await.is_err() {
            // Playback ended, so this sentence has nowhere to go.
            return Ok(());
        }
    }
}

/// Plays the synthesized sentences in the order they were queued.
///
/// `Ok(false)` means the listener left or the utterance was cancelled.
async fn play(
    mut handoff: mpsc::Receiver<Parts>,
    utterance: &Utterance,
    adapter: &'static str,
) -> anyhow::Result<bool> {
    let mut pacing = Pacing::new(utterance, adapter);
    while let Some(mut parts) = handoff.recv().await {
        // One resampler per sentence, so an HTTP chunk boundary never resets
        // its filter.
        let mut filter = None;
        while let Some(part) = parts.recv().await {
            let (pcm, rate) = part?;
            let converted;
            let pcm = if rate == WIRE_RATE {
                &pcm
            } else {
                let resampler = match &mut filter {
                    Some(resampler) => resampler,
                    None => filter.insert(StreamingResampler::new(rate, WIRE_RATE)?),
                };
                converted = encode(&resampler.push(&decode(&pcm))?);
                &converted
            };
            if !pacing.push(pcm).await? {
                return Ok(false);
            }
        }
        if let Some(mut filter) = filter {
            let tail = encode(&filter.finish()?);
            if !pacing.push(&tail).await? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Paces one utterance's packets into the device.
struct Pacing<'a> {
    utterance: &'a Utterance,
    adapter: &'static str,
    /// When the first packet left, which every later wait is measured from.
    origin: Option<Instant>,
    /// How much audio has been sent, which is how far ahead of playback it is.
    sent: Duration,
    produced: usize,
    started: bool,
}

impl<'a> Pacing<'a> {
    fn new(utterance: &'a Utterance, adapter: &'static str) -> Self {
        Self {
            utterance,
            adapter,
            origin: None,
            sent: Duration::ZERO,
            produced: 0,
            started: false,
        }
    }

    /// Sends `pcm` in packets, waiting only when the device would run further
    /// ahead of playback than its buffer needs.
    async fn push(&mut self, pcm: &[u8]) -> anyhow::Result<bool> {
        let cancel = &self.utterance.cancel;
        for packet in pcm.chunks(PACKET_BYTES) {
            self.produced += packet.len();
            anyhow::ensure!(
                self.produced <= synthesis::MAX_AUDIO,
                "speech exceeds audio budget"
            );
            if cancel.is_cancelled() {
                return Ok(false);
            }
            let duration = audio_duration(packet.len());
            let origin = *self.origin.get_or_insert_with(Instant::now);
            let wait = (self.sent + duration).saturating_sub(origin.elapsed() + LEAD);
            if !wait.is_zero() {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Ok(false),
                    () = tokio::time::sleep(wait) => {}
                }
            }
            let sent = self.utterance.send(w::AudioOutput {
                pcm: packet.to_vec(),
                sample_rate: WIRE_RATE,
                ..Default::default()
            });
            if !sent {
                return Ok(false);
            }
            if !self.started {
                self.started = true;
                self.record_first_audio();
            }
            self.sent += duration;
        }
        Ok(true)
    }

    /// Records the first audio the listener of this turn hears.
    fn record_first_audio(&self) {
        let Some(trace) = &self.utterance.trace else {
            return;
        };
        let hit = self.utterance.cache_hit.load(Ordering::Relaxed);
        trace.lock().tts_first_audio(hit, self.adapter);
    }
}

/// How long `bytes` of 16-bit mono audio at the wire rate plays for.
fn audio_duration(bytes: usize) -> Duration {
    Duration::from_secs_f64(bytes as f64 / f64::from(WIRE_RATE) / 2.0)
}

/// Releases the floor.
async fn close(utterance: &Utterance) {
    let (spoken, finished) = (
        utterance.companion_id.clone(),
        utterance.utterance_id.clone(),
    );
    let _completed = utterance
        .host
        .call(move |actor| {
            Box::pin(async move {
                crate::voice::finish_speech(actor, &spoken, &finished);
                Ok(())
            })
        })
        .await;
}
