//! Streaming synthesis: queued sentences converted and paced to the device.
//!
//! The actor holds the speech floor while this job runs, so a cancelled floor
//! stops the stream without waiting for the engine to answer.
//!
//! Sentences are synthesized ahead of the one that is playing, so a sentence
//! that takes the engine longer than its predecessor plays leaves no gap, and
//! the first burst of an utterance leaves without a single sleep: the client
//! buffers it, and this side only has to keep that buffer fed. The utterance's
//! first sentence goes to the engine first, because it is the one the listener
//! is waiting for, and the engine holds one sentence of the utterance at a time:
//! a streaming engine synthesizes in real time at best, so a second sentence
//! synthesized beside the one that is playing would starve its stream and cut
//! audible holes in it. The sentence after this one prepares everything its
//! engine can do without synthesizing as soon as it is dispatched, and waits only
//! for the engine stream of the sentence before it to end.
//!
//! The engine is read as fast as it answers, whatever the device is still
//! playing: the samples of a sentence are buffered, and only pacing holds them
//! back.
//!
//! An engine that takes text as it arrives speaks the whole utterance through
//! one [session](crate::plugins::provider::SpeechStream) instead: its clauses
//! reach it as they are queued, and its audio is played as the utterance's one
//! sentence, so pacing, resampling and the metrics stay on the path they were
//! on.

use super::{
    AudioPacket, Tuning, WIRE_RATE, synthesis,
    voicevox::{SynthGate, SynthHints},
};
use crate::{
    actor::Host,
    model::{Model, Models, protocol::SpeechParams, truncate},
    plugins::SpeechStream,
};
use ene_rpc as w;
use ene_rpc::pcm::{StreamingResampler, decode, encode, fade_in, fade_out};
use futures_util::StreamExt;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// How many sentences may be synthesized ahead of the one being played.
const PREFETCH_DEPTH: usize = 3;
/// The bytes of one audio packet: about 85 ms at 24 kHz, 16-bit mono.
const PACKET_BYTES: usize = 4096;
/// How far ahead of playback the device is fed before this side waits.
const LEAD: Duration = Duration::from_millis(1500);
/// The silence playback adds when the engine's last sentence was not the
/// utterance's last: 120 ms of 16-bit mono samples at the wire rate.
const TAIL_SILENCE_BYTES: usize = (WIRE_RATE as usize / 1000) * 120 * 2;
static TAIL_SILENCE: [u8; TAIL_SILENCE_BYTES] = [0; TAIL_SILENCE_BYTES];
/// The length of a sentence-boundary ramp: 5 ms at the wire rate.
const RAMP: usize = (WIRE_RATE as usize / 1000) * 5;
/// How loud a sentence boundary is before a ramp there is worth hearing.
const RAMP_THRESHOLD: f32 = 0.02;

/// One piece of one sentence's samples, as the engine produces them.
type Part = anyhow::Result<(Vec<u8>, u32)>;

/// One sentence's samples as the engine produces them.
///
/// The pieces are unbounded: the engine is read as fast as it answers, and
/// playback catches up from its own buffer instead of holding the engine back.
type Parts = mpsc::UnboundedReceiver<Part>;

/// One sentence handed to playback: the text it shows as a caption, empty when
/// the engine speaks the utterance as one stream, and its samples.
type Spoken = (String, Parts);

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

impl Utterance {
    /// Waits until nobody is talking on this utterance's device, so a voice
    /// starts only once the speaker is done. `false` when it was cancelled
    /// meanwhile.
    async fn wait_for_speaker(&self) -> bool {
        let mut route = self.host.audio_route.clone();
        tokio::select! {
            () = self.cancel.cancelled() => false,
            free = route.wait_for(|route| !route.listening.contains(&self.device_id)) => free.is_ok(),
        }
    }
}

/// The engine one utterance speaks through.
struct Engine {
    model: Arc<Model>,
    tuning: Tuning,
}

/// The signal one sentence gives the sentence after it.
///
/// The utterance's sentences are synthesized one after another: a sentence waits
/// for the engine stream of the one before it to end, so the engine is never
/// asked for two sentences at once. A sentence keeps the sender of its own
/// signal as a guard, so every way its synthesis can end - audio, failure,
/// cancellation, or a device that ended playback - fires it, and the sentence
/// behind it never waits for a signal that cannot come.
struct EngineEnd(Option<oneshot::Sender<()>>);

impl EngineEnd {
    /// A signal to fire, and the wait it answers.
    fn pair() -> (Self, oneshot::Receiver<()>) {
        let (fire, wait) = oneshot::channel();
        (Self(Some(fire)), wait)
    }
}

impl Drop for EngineEnd {
    fn drop(&mut self) {
        if let Some(fire) = self.0.take() {
            // The sentence behind this one may already be gone, which is no
            // failure: only a wait that is still there needs the signal.
            let _signalled = fire.send(());
        }
    }
}

/// One sentence's synthesis task: what it says, where its pieces go, and which
/// sentence of the utterance it is.
struct Sentence {
    model: Arc<Model>,
    utterance: Utterance,
    tuning: Tuning,
    text: String,
    hints: SynthHints,
    /// The pieces this sentence's samples reach playback in.
    parts: mpsc::UnboundedSender<Part>,
    /// The engine stream of the sentence before this one, which this sentence's
    /// synthesis waits behind. The sentence that opens the utterance waits for
    /// nothing.
    previous: Option<oneshot::Receiver<()>>,
    /// Tells the sentence after this one that this engine stream has ended.
    next: EngineEnd,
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
    let (handoff, played) = mpsc::channel::<Spoken>(PREFETCH_DEPTH);
    // Whether the sentence the producer dispatched last was the utterance's
    // own end, which decides the silence playback adds after it.
    let last_final = AtomicBool::new(false);
    let opened = engine
        .model
        .protocol
        .session(
            &engine.model,
            &utterance.voice,
            &engine.tuning,
            &utterance.cancel,
        )
        .await;
    let (spoken, played) = match opened {
        // An engine that takes text as it arrives speaks the whole utterance
        // through one session, so playback reads its audio as one sentence that
        // nothing follows: it ends the utterance and gains no silence after it.
        Some(session) => {
            last_final.store(true, Ordering::SeqCst);
            futures_util::future::join(
                forward(session, utterance, queue, handoff),
                play(played, utterance, engine.model.protocol(), &last_final),
            )
            .await
        }
        None => {
            futures_util::future::join(
                produce(&engine, utterance, queue, handoff, &last_final),
                play(played, utterance, engine.model.protocol(), &last_final),
            )
            .await
        }
    };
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

/// Feeds the utterance's clauses to its engine's session as they are queued.
///
/// The session's audio goes to playback as the utterance's one sentence, so
/// pacing, lip sync, resampling and the metrics all stay on the path they were
/// on. `true` means at least one clause reached the engine.
async fn forward(
    session: SpeechStream,
    utterance: &Utterance,
    queue: &mut mpsc::Receiver<String>,
    handoff: mpsc::Sender<Spoken>,
) -> bool {
    let SpeechStream { input, audio } = session;
    // The session's own buffer bounds the plugin, not the device: its audio is
    // moved into playback's pieces as fast as the plugin answers, so the session
    // is never read at the pace of what is playing.
    let (sounds, parts) = mpsc::unbounded_channel();
    drop(tokio::spawn(bridge(audio, sounds)));
    if handoff.send((String::new(), parts)).await.is_err() {
        // Playback ended before it began, so the session has nowhere to go.
        return false;
    }
    drop(handoff);
    let cancel = &utterance.cancel;
    let mut spoken = false;
    loop {
        let clause = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            clause = queue.recv() => clause,
        };
        // A closed queue says the utterance is over, which is what ends the
        // session once the clauses before it have been sent.
        let Some(clause) = clause else { break };
        let sent = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            sent = input.send(truncate(&clause, 4096).to_owned()) => sent,
        };
        if sent.is_err() {
            // The engine is not taking text any more, so the utterance is over.
            break;
        }
        spoken = true;
    }
    // Dropping the sender ends the session, so the engine sends the rest.
    spoken
}

/// Passes one session's audio on as fast as the session produces it.
///
/// The pieces are buffered instead of being handed to playback, so an engine
/// that answers ahead of the device is never read at the device's pace. The
/// utterance's audio budget is what keeps one that answers far ahead from filling
/// memory.
async fn bridge(mut audio: mpsc::Receiver<Part>, parts: mpsc::UnboundedSender<Part>) {
    let mut received = 0;
    while let Some(part) = audio.recv().await {
        if let Ok((pcm, _)) = &part {
            received += pcm.len();
            if received > synthesis::MAX_AUDIO {
                let _closed = parts.send(Err(anyhow::anyhow!("speech exceeds audio budget")));
                return;
            }
        }
        if parts.send(part).is_err() {
            // Playback ended, so the session has nowhere to go.
            return;
        }
    }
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
    Some(Engine {
        model: Arc::new(model),
        tuning,
    })
}

/// Hands the queued sentences to the engine, in the order they arrived.
///
/// Each sentence is synthesized by a task of its own, so dispatching one never
/// waits for the engine, but the engine sees them one at a time: a sentence's
/// synthesis waits for the engine stream of the sentence before it to end, which
/// is what keeps the audio of the sentence that is playing whole. `true` means at
/// least one sentence was spoken.
async fn produce(
    engine: &Engine,
    utterance: &Utterance,
    queue: &mut mpsc::Receiver<String>,
    handoff: mpsc::Sender<Spoken>,
    last_final: &AtomicBool,
) -> bool {
    let cancel = &utterance.cancel;
    let mut spoken = false;
    let mut position = 0;
    // The sentence the lookahead already took off the queue.
    let mut fetched = None;
    // The signal the sentence dispatched last fires once the engine is done
    // with it.
    let mut previous = None;
    loop {
        let Some(text) = next_sentence(cancel, queue, &mut fetched).await else {
            break;
        };
        // The lookahead never waits: a sentence that already follows means this
        // one is not the utterance's last, and only a queue that closed says it
        // is. A sentence fetched from a queue that is still open leaves the
        // utterance's end to playback.
        let final_chunk = match queue.try_recv() {
            Ok(following) => {
                fetched = Some(following);
                false
            }
            Err(mpsc::error::TryRecvError::Empty) => false,
            Err(mpsc::error::TryRecvError::Disconnected) => true,
        };
        // Only the first sentence of an utterance needs the engine's leading
        // silence, and only the last keeps its trailing silence.
        let hints = SynthHints {
            first_chunk: position == 0,
            final_chunk,
        };
        // The pieces are buffered without a bound on the playback side, so the
        // engine is read as fast as it answers; the sentence's own byte budget
        // is what keeps a runaway engine from filling memory.
        let (sender, parts) = mpsc::unbounded_channel();
        let (next, ended) = EngineEnd::pair();
        let caption = text.clone();
        drop(tokio::spawn(render(Sentence {
            model: Arc::clone(&engine.model),
            utterance: utterance.clone(),
            tuning: engine.tuning.clone(),
            text,
            hints,
            parts: sender,
            previous: previous.take(),
            next,
        })));
        previous = Some(ended);
        position += 1;
        last_final.store(final_chunk, Ordering::SeqCst);
        if handoff.send((caption, parts)).await.is_err() {
            break;
        }
        spoken = true;
    }
    spoken
}

/// The next sentence to hand to the engine: the one the lookahead already took,
/// or else the next one the queue yields.
async fn next_sentence(
    cancel: &CancellationToken,
    queue: &mut mpsc::Receiver<String>,
    fetched: &mut Option<String>,
) -> Option<String> {
    if let Some(sentence) = fetched.take() {
        return Some(sentence);
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        sentence = queue.recv() => sentence,
    }
}

/// Synthesizes one sentence into the pieces playback reads.
async fn render(sentence: Sentence) {
    // The failure playback still has to hear about is reported after the
    // sentence's engine stream is over, so it never delays the sentence behind
    // it.
    let parts = sentence.parts.clone();
    let collected = collect(sentence).await;
    if let Err(error) = collected {
        let _closed = parts.send(Err(error));
    }
}

/// Reads one sentence's samples off the engine into the pieces playback reads.
///
/// The engine is read as fast as it answers: the pieces are buffered instead of
/// being handed to playback, so a sentence the device is still playing never
/// holds the engine back. The signal this sentence gives the next one is held
/// here, so every way out of here fires it.
async fn collect(sentence: Sentence) -> anyhow::Result<()> {
    let Sentence {
        model,
        utterance,
        tuning,
        text,
        hints,
        parts,
        previous,
        // Never read: holding it for as long as the engine is read from is what
        // tells the sentence after this one that the engine is free.
        next: _finished,
    } = sentence;
    let cancel = &utterance.cancel;
    // The sentence that opens the utterance is the one the listener is waiting
    // for, so it is asked for at once. Every later sentence runs what its engine
    // can prepare without synthesizing - a VOICEVOX audio query - as soon as it
    // is dispatched, and only the synthesis itself waits for the engine stream of
    // the sentence before it to end.
    let gate = previous.map(|previous| {
        Box::pin(async move {
            // A signal that goes without firing says its sentence is over too.
            let _ended = previous.await;
        }) as SynthGate
    });
    let stream = synthesis::samples(
        &model,
        truncate(&text, 4096),
        SpeechParams {
            voice: &utterance.voice,
            tuning: &tuning,
            hints,
        },
        Some(&utterance.cache_hit),
        gate,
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
        if parts.send(Ok((pcm, rate))).is_err() {
            // Playback ended, so this sentence has nowhere to go.
            return Ok(());
        }
    }
}

/// Plays the synthesized sentences in the order they were queued.
///
/// `Ok(false)` means the listener left or the utterance was cancelled.
async fn play(
    mut handoff: mpsc::Receiver<Spoken>,
    utterance: &Utterance,
    adapter: &'static str,
    last_final: &AtomicBool,
) -> anyhow::Result<bool> {
    let mut pacing = Pacing::new(utterance, adapter);
    // One resampler for the whole utterance, so a boundary between two pieces
    // never resets its filter; a source that changes rate needs one of its own.
    let mut filter = None;
    // The utterance's first sentence follows silence, so it starts without a
    // fade; every later one joins the sentence before it.
    let mut shaper = Shaper::new(false);
    // When the sentence before the one arriving now ran out of pieces.
    let mut ended_at: Option<Instant> = None;
    while let Some((caption, mut parts)) = handoff.recv().await {
        pacing.caption = (!caption.is_empty()).then_some(caption);
        let mut ready = Vec::new();
        while let Some(part) = parts.recv().await {
            let (pcm, rate) = part?;
            if let Some(ended) = ended_at.take() {
                pacing.sentence_gap(ended.elapsed());
            }
            let mut samples = decode(&pcm);
            if rate != WIRE_RATE {
                samples = convert(&mut filter, rate, &samples)?;
            }
            shaper.push(&samples, &mut ready);
            if !push_samples(&mut pacing, &ready).await? {
                return Ok(false);
            }
            ready.clear();
        }
        ended_at = Some(Instant::now());
        shaper.finish(&mut ready);
        if !push_samples(&mut pacing, &ready).await? {
            return Ok(false);
        }
        ready.clear();
        shaper.next_sentence();
    }
    // The filter's tail belongs to the utterance's last sentence.
    if let Some((_, mut resampler)) = filter {
        let tail = resampler.finish()?;
        if !push_samples(&mut pacing, &tail).await? {
            return Ok(false);
        }
    }
    if pacing.produced > 0 && !last_final.load(Ordering::SeqCst) {
        // The last sentence the engine made was not the utterance's last, so
        // playback closes it with silence instead of cutting it off there.
        if !pacing.push(&TAIL_SILENCE).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Sends `samples` to the device in the format it plays.
async fn push_samples(pacing: &mut Pacing<'_>, samples: &[f32]) -> anyhow::Result<bool> {
    if samples.is_empty() {
        return Ok(true);
    }
    pacing.push(&encode(samples)).await
}

/// Converts `samples` from `rate` to the wire rate through one streaming filter,
/// which only a change of source rate replaces.
fn convert(
    filter: &mut Option<(u32, StreamingResampler)>,
    rate: u32,
    samples: &[f32],
) -> anyhow::Result<Vec<f32>> {
    if let Some((from, resampler)) = filter.as_mut()
        && *from == rate
    {
        return resampler.push(samples);
    }
    // A new rate needs a filter of its own, and the old one leaves what it still
    // held before it goes, so no audio is lost at the change.
    let mut converted = match filter.take() {
        Some((_, mut stale)) => stale.finish()?,
        None => Vec::new(),
    };
    let mut resampler = StreamingResampler::new(rate, WIRE_RATE)?;
    converted.extend(resampler.push(samples)?);
    *filter = Some((rate, resampler));
    Ok(converted)
}

/// Shapes one sentence's samples for playback.
///
/// A sentence that follows another is faded in, and every sentence keeps its
/// last samples back until it ends, so its end can be faded out: the listener
/// never hears one sentence cut into the next.
struct Shaper {
    /// The samples of the current sentence that have not left yet.
    held: Vec<f32>,
    /// Whether the current sentence still owes its fade in.
    fading_in: bool,
}

impl Shaper {
    /// A shaper for a sentence that does or does not follow another.
    fn new(fading_in: bool) -> Self {
        Self {
            held: Vec::new(),
            fading_in,
        }
    }

    /// Keeps the last samples of `samples` back and yields what the sentence can
    /// already play.
    fn push(&mut self, samples: &[f32], ready: &mut Vec<f32>) {
        self.held.extend_from_slice(samples);
        let playable = self.held.len().saturating_sub(RAMP);
        if playable == 0 {
            return;
        }
        if self.fading_in {
            // The first samples of a sentence decide how it joins the one before
            // it, so they only leave once all of them are here.
            if loud(&self.held[..RAMP]) {
                fade_in(&mut self.held, RAMP);
            }
            self.fading_in = false;
        }
        ready.extend(self.held.drain(..playable));
    }

    /// Yields the sentence's last samples, faded out when its end is loud.
    fn finish(&mut self, ready: &mut Vec<f32>) {
        // A sentence shorter than a ramp has no edge worth shaping: it is a
        // syllable, and a ramp at both ends would swallow it.
        if !self.fading_in && loud(&self.held) {
            fade_out(&mut self.held, RAMP);
        }
        self.fading_in = false;
        ready.append(&mut self.held);
    }

    /// Starts the next sentence, which follows the one just finished.
    fn next_sentence(&mut self) {
        self.fading_in = true;
    }
}

/// Whether any of `samples` is loud enough for a ramp at its edge to matter.
fn loud(samples: &[f32]) -> bool {
    samples.iter().any(|sample| sample.abs() > RAMP_THRESHOLD)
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
    /// Whether the device was already dry when the previous packet left, so a
    /// run of packets behind playback counts as the one underrun it is.
    behind: bool,
    /// The caption the next packet carries: the sentence it starts.
    caption: Option<String>,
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
            behind: false,
            caption: None,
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
            if !self.started && !self.utterance.wait_for_speaker().await {
                return Ok(false);
            }
            let duration = audio_duration(packet.len());
            let origin = *self.origin.get_or_insert_with(Instant::now);
            let elapsed = origin.elapsed();
            // The audio sent so far already reaches the present, so the device
            // has nothing left to play: this packet arrives with no lead.
            let behind = elapsed >= self.sent + duration;
            if behind && !self.behind {
                // A run of packets behind playback is the one underrun it is,
                // not one for each packet that arrives during it.
                self.record_underrun();
            }
            self.behind = behind;
            let wait = (self.sent + duration).saturating_sub(elapsed + LEAD);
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
                caption: self.caption.take().unwrap_or_default(),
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

    /// Records how long the device waited between two sentences' audio.
    fn sentence_gap(&self, gap: Duration) {
        if let Some(trace) = &self.utterance.trace {
            trace.lock().tts_sentence_gap(gap);
        }
    }

    /// Records that the device was left with nothing to play.
    fn record_underrun(&self) {
        if let Some(trace) = &self.utterance.trace {
            trace.lock().tts_underrun();
        }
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
