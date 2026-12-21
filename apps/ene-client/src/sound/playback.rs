//! Speaker playback: wire-rate resampling, the output stream and lip sync.

use super::{Amplitude, FarEndBus, LIP_GAIN};
use crate::network::Update;
use crate::overlay::core::frame::AvatarFrameState;
use anyhow::{Context, Result};
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::AudioOutput;
use ene_rpc::pcm::{StreamingResampler, WIRE_RATE, decode};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::Duration,
};
use tokio::sync::mpsc as updates_channel;

/// Longest audio the ring keeps queued, so a stalled device cannot grow without
/// bound. It is allocated once, per output stream.
const MAX_QUEUED_SECONDS: usize = 30;
/// How much of the far-end reference the ring keeps: the echo canceller learns
/// from what the speaker rendered, and a capture worker that stalls for longer
/// than this loses the oldest reference rather than its own timeline.
const FAR_REFERENCE_SECONDS: usize = 1;
/// How often the playback thread looks for a drained utterance and for a
/// converter that must be drained while it speaks.
///
/// The drain below fires a watermark before the device runs dry, so the check
/// has to come round well inside that window.
const ACTIVE_POLL: Duration = Duration::from_millis(20);
/// The same, while nothing is playing, so an idle thread costs nothing.
const IDLE_POLL: Duration = Duration::from_millis(250);
/// How little audio the ring may hold before the resampler is drained into it.
///
/// A sentence streams in with a second or two of lead queued, so the queue only
/// falls this low once the host has paused: that is exactly when the samples the
/// converter is still holding would otherwise be stranded.
const LOW_WATERMARK_MS: usize = 120;
/// How long a starved output decays into silence instead of stepping to zero.
const RELEASE_MS: u32 = 3;
/// How long the output fades back in when samples return after a dry spell.
const ATTACK_MS: u32 = 5;
/// How loud a reply stays while the user speaks over it.
const DUCK_GAIN: f32 = 0.25;
/// How far the gain moves toward its target each device frame: about 10 ms
/// from full to ducked at 48 kHz, quick but without a click.
const DUCK_STEP: f32 = 0.002;

/// The flags the producer and the output callback exchange without a lock.
#[derive(Default)]
struct Shared {
    /// Set when everything queued at `target` must be dropped unplayed.
    flush: AtomicBool,
    /// How many samples had been queued when the flush was requested.
    target: AtomicU64,
    /// Set when the packet marked the utterance over.
    ended: AtomicBool,
    /// Set by the callback when the device reported a failure.
    failed: AtomicBool,
    /// Set by the callback once an ended utterance has fully played.
    drained: AtomicBool,
    /// Set while the user speaks, so the reply plays on quietly.
    ducked: AtomicBool,
}

/// The sentence of a reply being heard, as the host captioned it.
///
/// The host marks the first packet of every sentence with its text, and the
/// client shows that text from the moment the sentence's first sample plays
/// until the next sentence starts. Positions are counted in samples handed to
/// the ring, so a caption waits exactly as long as its audio does.
#[derive(Default)]
struct Captions {
    /// Each caption still ahead of the played audio, with the position of the
    /// first sample of its sentence.
    pending: VecDeque<(u64, String)>,
    /// The caption of the sentence being heard, empty when none is.
    current: String,
}

impl Captions {
    /// Notes the caption of a sentence whose first sample lands at `position`.
    fn push(&mut self, position: u64, text: String) {
        self.pending.push_back((position, text));
    }

    /// Moves on to the sentence playing at `played`, popping every caption
    /// whose audio has started, and reports whether the shown text changed.
    fn advance(&mut self, played: u64) -> bool {
        let mut started = None;
        while self
            .pending
            .front()
            .is_some_and(|(position, _)| *position <= played)
        {
            started = self.pending.pop_front().map(|(_, text)| text);
        }
        // A sentence that has not started yet never replaces what is shown, and
        // one advance that passes several captions shows the last of them.
        let Some(text) = started else {
            return false;
        };
        let changed = self.current != text;
        self.current = text;
        changed
    }

    /// Forgets every caption, played or not.
    fn clear(&mut self) {
        self.pending.clear();
        self.current.clear();
    }

    fn current(&self) -> &str {
        &self.current
    }
}

pub(crate) struct Playback {
    stream: Option<cpal::Stream>,
    producer: Option<Producer<f32>>,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
    filter: Option<StreamingResampler>,
    /// The rate the ring and the converter run at, zero while no stream is open.
    device_rate: u32,
    /// The far-end reference the capture worker learns the echo path from.
    far_end: FarEndBus,
    /// Samples handed to the ring, so a flush can name how many to discard.
    queued: u64,
    /// The sentence being heard, handed over with the reply's audio.
    captions: Captions,
    /// Set once per overflow so a stall logs a single warning.
    starved: bool,
    pub companion: String,
    pub utterance: String,
    interrupted: String,
}

impl Playback {
    pub(crate) fn new(frame: Arc<AvatarFrameState>, far_end: FarEndBus) -> Self {
        Self {
            stream: None,
            producer: None,
            shared: Arc::new(Shared::default()),
            frame,
            filter: None,
            device_rate: 0,
            far_end,
            queued: 0,
            captions: Captions::default(),
            starved: false,
            companion: String::new(),
            utterance: String::new(),
            interrupted: String::new(),
        }
    }

    pub(crate) fn push(&mut self, packet: &AudioOutput) -> Result<()> {
        if packet.stop {
            if packet.utterance_id.is_empty() {
                if packet.companion_id.is_empty() || packet.companion_id == self.companion {
                    self.interrupt();
                }
            } else {
                // The stop may precede the first samples or arrive after a replacement.
                self.interrupted.clone_from(&packet.utterance_id);
                if self.utterance == packet.utterance_id {
                    self.clear();
                }
            }
            return Ok(());
        }
        if !self.interrupted.is_empty() && self.interrupted == packet.utterance_id {
            return Ok(());
        }
        if self.utterance != packet.utterance_id {
            self.clear();
            self.begin(&packet.companion_id, &packet.utterance_id);
        }
        if let Err(error) = self.ensure_stream() {
            // Nothing will play, so let go of the utterance rather than show it
            // as speaking; the rest of its packets are skipped.
            self.interrupted.clone_from(&packet.utterance_id);
            self.clear();
            return Err(error);
        }
        self.shared.drained.store(false, Ordering::Relaxed);
        // The caption names the sentence this packet starts, so it is recorded
        // where its first sample lands once the packet is queued.
        if !packet.caption.is_empty() {
            self.captions.push(self.queued, packet.caption.clone());
        }
        let decoded = decode(&packet.pcm);
        let samples = match self.filter.as_mut() {
            Some(filter) => filter.push(&decoded)?,
            None => decoded,
        };
        self.enqueue(&samples);
        if packet.end {
            let tail = match self.filter.as_mut() {
                Some(filter) => filter.finish()?,
                None => Vec::new(),
            };
            self.enqueue(&tail);
            self.shared.ended.store(true, Ordering::Release);
        }
        self.frame.set_playing(true);
        Ok(())
    }

    fn begin(&mut self, companion: &str, utterance: &str) {
        self.companion = companion.to_owned();
        self.utterance = utterance.to_owned();
        self.frame.set_speaker(companion);
    }

    /// Queues decoded samples, dropping the newest when the device has stalled.
    fn enqueue(&mut self, samples: &[f32]) {
        let Some(producer) = self.producer.as_mut() else {
            return;
        };
        for &sample in samples {
            if producer.push(sample).is_err() {
                if !self.starved {
                    self.starved = true;
                    tracing::warn!("the audio output fell behind; dropping samples");
                }
                return;
            }
            self.queued += 1;
        }
    }

    /// Converts whatever the resampler is still holding once the ring runs low.
    ///
    /// The converter only emits whole chunks, so the last 20-40 ms of every
    /// packet waits inside it until more input arrives. While the host keeps the
    /// ring full that wait is invisible, but when it pauses between sentences
    /// the ring runs dry with the end of the sentence still held: the device
    /// clicks mid-word, and the stranded tail then plays a packet late, as a
    /// second click. Draining it into the ring keeps the sentence ending where
    /// it was spoken, and the next packet simply continues through a fresh
    /// converter.
    ///
    /// Reports whether anything was drained. A cleared utterance is never
    /// drained: [`Self::clear`] resets the converter, so no tail of dropped
    /// audio is left behind to play.
    fn drain_low(&mut self) -> Result<bool> {
        if self.utterance.is_empty() || self.device_rate == 0 {
            return Ok(false);
        }
        let Some(queued) = self.queued_frames() else {
            return Ok(false);
        };
        if queued >= low_watermark(self.device_rate) {
            return Ok(false);
        }
        let Some(filter) = self.filter.as_mut() else {
            return Ok(false);
        };
        if filter.stranded() == 0 {
            return Ok(false);
        }
        let tail = match filter.finish() {
            Ok(tail) => tail,
            Err(error) => {
                // Nothing would ever convert what it still holds, so the state
                // is dropped rather than replayed on top of the next packet.
                filter.reset();
                return Err(error);
            }
        };
        self.enqueue(&tail);
        Ok(true)
    }

    /// How many device frames the ring is holding, unplayed.
    fn queued_frames(&self) -> Option<usize> {
        let producer = self.producer.as_ref()?;
        Some(producer.buffer().capacity() - producer.slots())
    }

    /// Moves the captions on to the sentence being heard.
    ///
    /// What played is everything handed to the ring minus what the ring still
    /// holds; without a stream nothing has played, so no caption moves.
    fn advance_captions(&mut self) -> bool {
        let Some(unplayed) = self.queued_frames() else {
            return false;
        };
        let played = self.queued.saturating_sub(unplayed as u64);
        self.captions.advance(played)
    }

    /// The sentence being heard right now, empty when none is.
    fn caption(&self) -> &str {
        self.captions.current()
    }

    /// Opens the output stream, replacing one the device reported as failed.
    fn ensure_stream(&mut self) -> Result<()> {
        if self.shared.failed.swap(false, Ordering::Relaxed) {
            tracing::warn!("reopening the audio output after a device error");
            // The stream goes first so its callback releases the ring.
            self.stream = None;
            self.producer = None;
            self.device_rate = 0;
        }
        if self.stream.is_some() {
            return Ok(());
        }
        let device = cpal::default_host()
            .default_output_device()
            .context("no audio output device")?;
        let format = device.default_output_config()?;
        let config = format.config();
        let rate = config.sample_rate;
        let filter = (rate != WIRE_RATE)
            .then(|| StreamingResampler::new(WIRE_RATE, rate))
            .transpose()?;
        self.shared.flush.store(false, Ordering::Relaxed);
        self.shared.target.store(0, Ordering::Relaxed);
        self.shared.ended.store(false, Ordering::Relaxed);
        self.queued = 0;
        // Positions start again from zero, so the captions counted against the
        // old ring mean nothing now.
        self.captions.clear();
        self.starved = false;
        let (producer, consumer) = RingBuffer::new(rate as usize * MAX_QUEUED_SECONDS);
        // The echo canceller's reference: a lock-free ring the output callback
        // fills with the samples it actually renders, one second deep.
        let (far_producer, far_consumer) = RingBuffer::new(rate as usize * FAR_REFERENCE_SECONDS);
        self.far_end.publish(rate, far_consumer);
        let stream = build(
            &device,
            &config,
            format.sample_format(),
            OutputRings {
                speaker: consumer,
                far: far_producer,
            },
            Arc::clone(&self.shared),
            Arc::clone(&self.frame),
        )?;
        stream.play()?;
        self.filter = filter;
        self.device_rate = rate;
        self.producer = Some(producer);
        self.stream = Some(stream);
        Ok(())
    }

    /// Lets go of an utterance whose audio has fully played, reporting whether
    /// it did so the caller can redraw.
    pub(crate) fn settle(&mut self) -> bool {
        if self.utterance.is_empty() || !self.shared.drained.swap(false, Ordering::Acquire) {
            return false;
        }
        self.utterance.clear();
        self.companion.clear();
        self.captions.clear();
        self.frame.set_speaker("");
        true
    }

    pub(crate) fn duck(&self, on: bool) {
        self.shared.ducked.store(on, Ordering::Relaxed);
    }

    pub(crate) fn interrupt(&mut self) {
        if !self.utterance.is_empty() {
            self.interrupted.clone_from(&self.utterance);
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        // Asks the callback to drop what it has queued but not played yet.
        self.shared.target.store(self.queued, Ordering::Relaxed);
        self.shared.flush.store(true, Ordering::Release);
        self.shared.ended.store(false, Ordering::Relaxed);
        // The cleared audio never reaches the room, so the echo canceller must
        // not keep hunting the echo of a reply that was dropped.
        self.far_end.mark_reset();
        self.starved = false;
        self.frame.set_speaker("");
        if let Some(filter) = self.filter.as_mut() {
            filter.reset();
        }
        self.utterance.clear();
        self.companion.clear();
        self.captions.clear();
    }
}

/// What the UI asks the playback thread to do.
enum Command {
    /// Opens the output device before the first packet of a reply arrives.
    Warm,
    Push(Box<AudioOutput>),
    Interrupt,
    Duck(bool),
    Clear,
    SetSpeaker(bool),
    Shutdown,
}

/// The playback state the UI thread reads without waiting for the device.
#[derive(Debug)]
struct Ui {
    /// True while an utterance has audio queued or playing.
    speaking: AtomicBool,
    /// Mirrors the persisted speaker switch.
    speaker: AtomicBool,
    /// The companion whose reply is playing, so another device can take over.
    companion: Mutex<String>,
    /// The sentence being heard, so the bubble can show it as it plays.
    caption: Mutex<String>,
}

/// The one end of the command channel: the thread is told to stop once the last
/// handle is gone.
struct Commands(mpsc::Sender<Command>);

impl Drop for Commands {
    fn drop(&mut self) {
        let _sent = self.0.send(Command::Shutdown);
    }
}

/// Hands playback work to the thread that owns the output device.
///
/// `cpal::Stream` is not `Send` on every platform, so the stream, the resampler
/// and the queued audio all stay on one dedicated thread. The UI thread only
/// sends commands and reads the shared flags, which keeps every packet of a
/// reply off the render loop.
#[derive(Clone)]
pub(crate) struct PlaybackHandle {
    commands: Arc<Commands>,
    shared: Arc<Ui>,
    frame: Arc<AvatarFrameState>,
    far_end: FarEndBus,
}

impl PlaybackHandle {
    /// Starts the playback thread. `updates` carries state transitions only.
    pub(crate) fn spawn(
        frame: Arc<AvatarFrameState>,
        speaker: bool,
        updates: updates_channel::Sender<Update>,
    ) -> Self {
        let (commands, incoming) = mpsc::channel();
        let shared = Arc::new(Ui {
            speaking: AtomicBool::new(false),
            speaker: AtomicBool::new(speaker),
            companion: Mutex::new(String::new()),
            caption: Mutex::new(String::new()),
        });
        let far_end = FarEndBus::new();
        let player = Player {
            playback: Playback::new(Arc::clone(&frame), far_end.clone()),
            shared: Arc::clone(&shared),
            updates,
            speaking: false,
        };
        let spawned = thread::Builder::new()
            .name("ene-playback".into())
            .spawn(move || player.run(&incoming));
        if let Err(error) = spawned {
            tracing::warn!(%error, "the audio output thread could not start");
        }
        Self {
            commands: Arc::new(Commands(commands)),
            shared,
            frame,
            far_end,
        }
    }

    /// The far-end reference the microphone's echo canceller learns from.
    pub(crate) fn far_end(&self) -> FarEndBus {
        self.far_end.clone()
    }

    /// Opens the output device ahead of the first reply.
    pub(crate) fn warm(&self) {
        self.send(Command::Warm);
    }

    /// Queues one packet of a reply.
    pub(crate) fn push(&self, packet: &AudioOutput) {
        self.send(Command::Push(Box::new(packet.clone())));
    }

    /// Drops what is queued, e.g. because the user started talking.
    pub(crate) fn interrupt(&self) {
        self.send(Command::Interrupt);
    }

    /// Lowers the reply while the user speaks, or brings it back.
    pub(crate) fn duck(&self, on: bool) {
        self.send(Command::Duck(on));
    }

    pub(crate) fn clear(&self) {
        self.send(Command::Clear);
    }

    /// Mirrors the persisted speaker switch onto the output device.
    pub(crate) fn set_speaker(&self, enabled: bool) {
        self.send(Command::SetSpeaker(enabled));
    }

    /// True while a reply is queued or playing.
    pub(crate) fn speaking(&self) -> bool {
        self.shared.speaking.load(Ordering::Relaxed)
    }

    /// The companion whose reply is playing, empty when nothing is.
    pub(crate) fn companion(&self) -> String {
        self.shared
            .companion
            .lock()
            .map_or_else(|_| String::new(), |companion| companion.clone())
    }

    /// The sentence being heard right now, empty when none is.
    pub(crate) fn caption(&self) -> String {
        self.shared
            .caption
            .lock()
            .map_or_else(|_| String::new(), |caption| caption.clone())
    }

    /// The lip driver's meter, shared with the microphone's echo guard.
    pub(crate) fn amplitude(&self) -> Amplitude {
        self.frame.meter()
    }

    fn send(&self, command: Command) {
        if self.commands.0.send(command).is_err() {
            tracing::debug!("the audio output thread has stopped");
        }
    }
}

/// The playback thread: one command at a time, then a settle poll.
struct Player {
    playback: Playback,
    shared: Arc<Ui>,
    updates: updates_channel::Sender<Update>,
    /// The speaking state the UI was last told about.
    speaking: bool,
}

impl Player {
    fn run(mut self, commands: &Receiver<Command>) {
        loop {
            let timeout = if self.speaking {
                ACTIVE_POLL
            } else {
                IDLE_POLL
            };
            match commands.recv_timeout(timeout) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(command) => self.apply(command),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.poll();
        }
    }

    /// Runs one command on the thread that owns the device.
    fn apply(&mut self, command: Command) {
        match command {
            Command::Warm => self.warm(),
            Command::Push(packet) => self.push(&packet),
            Command::Interrupt => self.playback.interrupt(),
            Command::Duck(on) => self.playback.duck(on),
            Command::Clear => self.playback.clear(),
            Command::SetSpeaker(enabled) => self.speaker(enabled),
            Command::Shutdown => {}
        }
        self.publish();
    }

    /// Keeps the device open, so the first packet of a reply plays at once.
    fn warm(&mut self) {
        if !self.speaker_enabled() {
            return;
        }
        if let Err(error) = self.playback.ensure_stream() {
            tracing::debug!(%error, "the audio output device is not ready");
        }
    }

    fn push(&mut self, packet: &AudioOutput) {
        if !self.speaker_enabled() {
            return;
        }
        if self.playback.push(packet).is_err() {
            let _sent = self
                .updates
                .try_send(Update::AudioError("音声出力を開けません。".into()));
        }
    }

    fn speaker(&mut self, enabled: bool) {
        self.shared.speaker.store(enabled, Ordering::Relaxed);
        if enabled {
            self.warm();
        } else {
            self.playback.clear();
        }
    }

    fn speaker_enabled(&self) -> bool {
        self.shared.speaker.load(Ordering::Relaxed)
    }

    /// Lets go of an utterance whose audio has fully played, and keeps the
    /// device fed with the tail the converter is still holding.
    fn poll(&mut self) {
        if let Err(error) = self.playback.drain_low() {
            tracing::warn!(%error, "the audio the converter held could not be queued");
        }
        let _settled = self.playback.settle();
        self.publish();
    }

    /// Publishes the speaking state and the sentence being heard, so the pod
    /// and the bubble redraw once per transition and once per sentence.
    fn publish(&mut self) {
        let speaking = !self.playback.utterance.is_empty();
        self.shared.speaking.store(speaking, Ordering::Relaxed);
        if let Ok(mut companion) = self.shared.companion.lock() {
            companion.clone_from(&self.playback.companion);
        }
        let moved = self.publish_caption();
        if speaking != self.speaking {
            self.speaking = speaking;
            let _sent = self.updates.try_send(Update::Speaking);
        }
        if moved {
            let _sent = self.updates.try_send(Update::Caption);
        }
    }

    /// Moves on to the sentence being heard and stores it for the UI, reporting
    /// whether the caption the bubble shows changed.
    ///
    /// A cleared reply lets go of its caption without anything playing, so the
    /// stored text is compared as well as what the advance reported.
    fn publish_caption(&mut self) -> bool {
        let advanced = self.playback.advance_captions();
        let Ok(mut caption) = self.shared.caption.lock() else {
            return false;
        };
        let differs = caption.as_str() != self.playback.caption();
        if differs {
            caption.clear();
            caption.push_str(self.playback.caption());
        }
        advanced || differs
    }
}

/// The rings the output callback owns: the speaker's queue it drains, and the
/// far-end reference it fills for the echo canceller.
struct OutputRings {
    speaker: Consumer<f32>,
    far: Producer<f32>,
}

/// The frames one ramp of `millis` covers at `rate`, never fewer than one.
fn ramp_frames(rate: u32, millis: u32) -> usize {
    (rate as usize * millis as usize / 1_000).max(1)
}

/// How little audio the ring may hold before the converter is drained.
fn low_watermark(rate: u32) -> usize {
    rate as usize * LOW_WATERMARK_MS / 1_000
}

/// The ramps the output callback renders a starving device with.
///
/// A callback that steps from a playing sample straight to zero and back
/// clicks at both ends of every gap. The declicker decays from the last sample
/// it rendered into exact silence over [`RELEASE_MS`] once the ring runs dry,
/// and fades the samples that follow a dry spell in over [`ATTACK_MS`]. It is
/// pure and allocation-free, so the callback keeps it on its own stack.
#[derive(Default)]
struct Declicker {
    /// The last sample rendered, which a decay starts from.
    last: f32,
    /// Set once the ring ran dry, until samples return.
    dry: bool,
    /// Device frames left in the decay into silence.
    release: usize,
    /// Device frames left in the fade back in.
    attack: usize,
}

impl Declicker {
    /// Renders one device frame from the sample just popped, when there was one.
    ///
    /// A steady stream passes through unchanged. With no sample the output
    /// decays from the last rendered sample to exact silence within
    /// [`RELEASE_MS`], and the samples that return after a dry spell are faded
    /// in within [`ATTACK_MS`], so neither end of a gap steps the waveform.
    fn render(&mut self, sample: Option<f32>, rate: u32) -> f32 {
        let Some(sample) = sample else {
            if !self.dry {
                self.dry = true;
                self.attack = 0;
                self.release = ramp_frames(rate, RELEASE_MS);
            }
            if self.release == 0 {
                return 0.;
            }
            // The decay starts one step below the last sample, so a gap never
            // repeats it, and it reaches exact silence on its last frame.
            self.release -= 1;
            return self.last * (self.release as f32 / ramp_frames(rate, RELEASE_MS) as f32);
        };
        if self.dry {
            self.dry = false;
            self.release = 0;
            self.attack = ramp_frames(rate, ATTACK_MS);
        }
        let rendered = if self.attack == 0 {
            sample
        } else {
            let ramp = ramp_frames(rate, ATTACK_MS);
            let gain = (ramp - self.attack + 1) as f32 / ramp as f32;
            self.attack -= 1;
            sample * gain
        };
        self.last = rendered;
        rendered
    }
}

/// How much audio must be queued before playback starts, or resumes after the
/// ring ran dry, unless the utterance has already ended.
const REFILL_MS: usize = 250;

/// Holds playback back until the ring has a lead again.
///
/// An engine slower than real time delivers each packet just after the one
/// before it played out. Resuming on every packet turns that into a gap every
/// 85 ms, which is heard as crackling; waiting for a quarter second of lead
/// turns it into a rare pause between words.
struct Refill {
    waiting: bool,
}

impl Default for Refill {
    fn default() -> Self {
        Self { waiting: true }
    }
}

impl Refill {
    /// Whether a frame may be taken from a ring holding `queued` samples.
    fn admit(&mut self, queued: usize, ended: bool, threshold: usize) -> bool {
        if self.waiting && (queued >= threshold || ended) {
            self.waiting = false;
        }
        !self.waiting
    }

    /// Notes that the ring had nothing for a frame.
    fn dry(&mut self) {
        self.waiting = true;
    }
}

fn refill_frames(rate: u32) -> usize {
    rate as usize * REFILL_MS / 1_000
}

/// Starts a stream whose callback only moves samples out of the ring.
fn build(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    rings: OutputRings,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => output::<f32>(device, config, rings, shared, frame),
        SampleFormat::I16 => output::<i16>(device, config, rings, shared, frame),
        SampleFormat::I32 => output::<i32>(device, config, rings, shared, frame),
        SampleFormat::F64 => output::<f64>(device, config, rings, shared, frame),
        SampleFormat::U16 => output::<u16>(device, config, rings, shared, frame),
        _ => anyhow::bail!("the audio output format is unsupported"),
    }
    .map_err(anyhow::Error::from)
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    rings: OutputRings,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
) -> Result<cpal::Stream, cpal::Error> {
    let OutputRings {
        speaker: mut consumer,
        far: mut far_producer,
    } = rings;
    let channels = usize::from(config.channels).max(1);
    let rate = config.sample_rate;
    let failure = Arc::clone(&shared);
    let mut played = 0_u64;
    let mut declick = Declicker::default();
    let mut refill = Refill::default();
    let threshold = refill_frames(rate);
    let mut gain = 1.0_f32;
    device.build_output_stream(
        *config,
        move |buffer: &mut [T], _| {
            if shared.flush.swap(false, Ordering::Acquire) {
                let target = shared.target.load(Ordering::Relaxed);
                while played < target {
                    if consumer.pop().is_err() {
                        break;
                    }
                    played += 1;
                }
            }
            let count = buffer.len() / channels;
            let mut energy = 0.0;
            let target = if shared.ducked.load(Ordering::Relaxed) {
                DUCK_GAIN
            } else {
                1.0
            };
            let ended = shared.ended.load(Ordering::Acquire);
            for slot in buffer.chunks_mut(channels) {
                let popped = if refill.admit(consumer.slots(), ended, threshold) {
                    consumer.pop().ok()
                } else {
                    None
                };
                match popped {
                    Some(_) => played += 1,
                    None => refill.dry(),
                }
                gain += (target - gain).clamp(-DUCK_STEP, DUCK_STEP);
                let sample = declick.render(popped, rate) * gain;
                // The echo canceller's reference: never a lock, never an
                // allocation, and a full ring only drops the reference. Every
                // rendered frame is published, the decays and the fades
                // included, so the reference stays the timeline the room
                // actually heard instead of one with the gaps cut out of it.
                let _published = far_producer.push(sample);
                energy += sample * sample;
                slot.fill(sample.to_sample::<T>());
            }
            // An ended utterance counts as drained only once the ring is empty:
            // the packet that ended it flushed the converter's tail into the
            // ring, so an empty ring means nothing is held anywhere.
            if shared.ended.load(Ordering::Acquire) && consumer.is_empty() {
                shared.ended.store(false, Ordering::Relaxed);
                shared.drained.store(true, Ordering::Release);
                frame.set_playing(false);
            }
            frame.set_amplitude((energy / count.max(1) as f32).sqrt() * LIP_GAIN);
        },
        move |error| {
            tracing::warn!(%error, "the audio output stream failed");
            failure.failed.store(true, Ordering::Relaxed);
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_audio_and_stop_from_an_interrupted_utterance_leave_the_new_speaker_alone() {
        let mut playback = Playback::new(Arc::new(AvatarFrameState::default()), FarEndBus::new());
        playback.begin("ene", "new");
        let mut old = AudioOutput {
            companion_id: "ene".into(),
            utterance_id: "old".into(),
            stop: true,
            ..Default::default()
        };
        playback.push(&old).unwrap();
        old.stop = false;
        playback.push(&old).unwrap();
        assert_eq!(playback.utterance, "new");
    }
    #[test]
    fn clearing_playback_drops_the_companion_and_the_utterance() {
        let frame = Arc::new(AvatarFrameState::default());
        let mut playback = Playback::new(frame.clone(), FarEndBus::new());
        playback.begin("companion-a", "utterance-1");
        frame.set_playing(true);
        frame.set_amplitude(0.4);
        frame.speaking(|speaker, rms| assert_eq!((speaker, rms), ("companion-a", 0.4)));

        playback.clear();

        assert_eq!(playback.companion, "");
        assert_eq!(playback.utterance, "");
        assert!(!frame.playing());
        frame.speaking(|speaker, rms| assert_eq!((speaker, rms), ("", 0.)));
    }

    #[test]
    fn a_fully_played_utterance_is_no_longer_speaking() {
        let mut playback = Playback::new(Arc::new(AvatarFrameState::default()), FarEndBus::new());
        playback.begin("ene", "reply");
        assert!(!playback.settle());
        playback.shared.drained.store(true, Ordering::Release);
        assert!(playback.settle());
        assert_eq!(playback.utterance, "");
        assert!(!playback.settle());
    }

    #[test]
    fn clearing_names_the_samples_queued_so_far() {
        let frame = Arc::new(AvatarFrameState::default());
        let mut playback = Playback::new(frame, FarEndBus::new());
        playback.queued = 4_800;
        playback.clear();
        assert_eq!(playback.shared.target.load(Ordering::Relaxed), 4_800);
        assert!(playback.shared.flush.load(Ordering::Relaxed));
    }

    /// The companion the shared state names, as the UI thread would read it.
    fn companion(shared: &Ui) -> String {
        shared
            .companion
            .lock()
            .map_or_else(|_| String::new(), |companion| companion.clone())
    }

    /// A player whose shared state the test can inspect without a device.
    fn player(speaker: bool) -> (Player, Arc<Ui>, updates_channel::Receiver<Update>) {
        let (updates, incoming) = updates_channel::channel(8);
        let shared = Arc::new(Ui {
            speaking: AtomicBool::new(false),
            speaker: AtomicBool::new(speaker),
            companion: Mutex::new(String::new()),
            caption: Mutex::new(String::new()),
        });
        let player = Player {
            playback: Playback::new(Arc::new(AvatarFrameState::default()), FarEndBus::new()),
            shared: Arc::clone(&shared),
            updates,
            speaking: false,
        };
        (player, shared, incoming)
    }

    #[test]
    fn a_silenced_player_ignores_the_packets_of_a_reply() {
        let (mut player, shared, mut updates) = player(false);
        player.apply(Command::Push(Box::new(AudioOutput {
            companion_id: "ene".into(),
            utterance_id: "reply".into(),
            pcm: vec![0; 320],
            ..Default::default()
        })));
        assert_eq!(player.playback.utterance, "");
        assert!(!shared.speaking.load(Ordering::Relaxed));
        assert_eq!(player.playback.companion, "");
        assert!(matches!(
            updates.try_recv(),
            Err(updates_channel::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_playing_reply_is_reported_once_and_the_interrupt_settles_it() {
        let (mut player, shared, mut updates) = player(true);
        player.playback.begin("ene", "reply");
        player.publish();
        assert!(shared.speaking.load(Ordering::Relaxed));
        assert_eq!(companion(&shared), "ene");
        assert!(matches!(updates.try_recv(), Ok(Update::Speaking)));
        assert!(matches!(
            updates.try_recv(),
            Err(updates_channel::error::TryRecvError::Empty)
        ));

        player.apply(Command::Interrupt);
        assert!(!shared.speaking.load(Ordering::Relaxed));
        assert_eq!(companion(&shared), "");
        assert!(matches!(updates.try_recv(), Ok(Update::Speaking)));
        assert_eq!(player.playback.utterance, "");
    }

    #[test]
    fn clearing_drops_the_playing_companion_and_reports_it() {
        let (mut player, shared, mut updates) = player(true);
        player.playback.begin("ene", "reply");
        player.publish();
        let _reported = updates.try_recv();
        player.apply(Command::Clear);
        assert!(!shared.speaking.load(Ordering::Relaxed));
        assert_eq!(player.playback.companion, "");
        assert!(matches!(updates.try_recv(), Ok(Update::Speaking)));
    }

    #[test]
    fn the_speaker_switch_mirrors_the_persisted_setting() {
        let (mut player, shared, _updates) = player(true);
        player.apply(Command::SetSpeaker(false));
        assert!(!shared.speaker.load(Ordering::Relaxed));
        assert_eq!(player.playback.utterance, "");
        player.apply(Command::SetSpeaker(true));
        assert!(shared.speaker.load(Ordering::Relaxed));
    }

    #[test]
    fn dropping_the_last_handle_tells_the_thread_to_stop() {
        let (sender, incoming) = mpsc::channel();
        drop(Commands(sender));
        assert!(matches!(incoming.recv(), Ok(Command::Shutdown)));
    }

    #[test]
    fn a_silenced_handle_stays_quiet_and_shuts_down() {
        let (updates, _incoming) = updates_channel::channel(8);
        let handle = PlaybackHandle::spawn(Arc::new(AvatarFrameState::default()), false, updates);
        handle.warm();
        handle.push(&AudioOutput {
            companion_id: "ene".into(),
            utterance_id: "reply".into(),
            pcm: vec![0; 320],
            ..Default::default()
        });
        handle.interrupt();
        handle.clear();
        assert!(!handle.speaking());
        assert_eq!(handle.companion(), "");
        assert_eq!(handle.caption(), "");
    }

    #[test]
    fn a_caption_shows_only_once_its_sentence_is_heard() {
        let mut captions = Captions::default();
        captions.push(1_000, "はじめまして。".into());
        assert!(!captions.advance(999), "nothing has played yet");
        assert_eq!(captions.current(), "");
        assert!(captions.advance(1_000));
        assert_eq!(captions.current(), "はじめまして。");
    }

    #[test]
    fn one_advance_that_passes_several_sentences_shows_the_last() {
        let mut captions = Captions::default();
        captions.push(0, "一つ目。".into());
        captions.push(100, "二つ目。".into());
        captions.push(200, "三つ目。".into());
        assert!(captions.advance(500));
        assert_eq!(captions.current(), "三つ目。");
        assert!(!captions.advance(900), "no caption is left ahead");
        assert_eq!(captions.current(), "三つ目。");
    }

    #[test]
    fn the_same_sentence_again_is_no_change() {
        let mut captions = Captions::default();
        captions.push(0, "同じ文。".into());
        assert!(captions.advance(0));
        captions.push(100, "同じ文。".into());
        assert!(!captions.advance(100), "the shown text did not change");
        assert_eq!(captions.current(), "同じ文。");
    }

    #[test]
    fn clearing_drops_the_pending_and_the_shown_caption() {
        let mut captions = Captions::default();
        captions.push(0, "今の文。".into());
        captions.push(100, "次の文。".into());
        assert!(captions.advance(0));
        assert_eq!(captions.current(), "今の文。");
        captions.clear();
        assert_eq!(captions.current(), "");
        assert!(!captions.advance(1_000), "nothing is left to move on to");
    }

    /// One 440 Hz sample at the wire rate, so a converted packet carries signal.
    fn tone(index: usize) -> f32 {
        (std::f64::consts::TAU * 440.0 * index as f64 / f64::from(WIRE_RATE)).sin() as f32 * 0.5
    }

    /// One sample of a 100 Hz tone, slow enough that the seam between two
    /// packets is small next to the click a step test looks for.
    fn soft_tone(index: usize) -> f32 {
        (std::f64::consts::TAU * 100.0 * index as f64 / f64::from(WIRE_RATE)).sin() as f32 * 0.5
    }

    /// One packet of a sentence: the tone from `start`, fading into silence
    /// over its last 10 ms the way the host ends a sentence before it pauses.
    fn sentence(start: usize, len: usize) -> Vec<f32> {
        let fade = (WIRE_RATE as usize / 100).max(1);
        (start..start + len)
            .map(|index| {
                let left = (start + len - index).min(fade);
                soft_tone(index) * left as f32 / fade as f32
            })
            .collect()
    }

    #[test]
    fn a_dry_ring_waits_for_a_lead_before_it_plays_again() {
        let mut refill = Refill::default();
        // A reply starts only once a quarter second is queued.
        assert!(!refill.admit(100, false, 1_000));
        assert!(refill.admit(1_000, false, 1_000));
        // Once playing, a thin ring keeps playing until it runs dry.
        assert!(refill.admit(10, false, 1_000));
        refill.dry();
        // A packet that arrives just after it dried does not restart it.
        assert!(!refill.admit(400, false, 1_000));
        assert!(refill.admit(1_000, false, 1_000));
    }

    #[test]
    fn the_last_words_of_an_ended_reply_play_without_a_lead() {
        let mut refill = Refill::default();
        assert!(refill.admit(10, true, 1_000));
        refill.dry();
        assert!(refill.admit(0, true, 1_000));
    }

    /// Plays `frames` device frames the way the output callback does.
    fn play(
        consumer: &mut Consumer<f32>,
        declick: &mut Declicker,
        rate: u32,
        frames: usize,
    ) -> Vec<f32> {
        (0..frames)
            .map(|_| declick.render(consumer.pop().ok(), rate))
            .collect()
    }

    /// Everything the ring holds, as the output callback would drain it.
    fn pop_all(consumer: &mut Consumer<f32>) -> Vec<f32> {
        let mut samples = Vec::new();
        while let Ok(sample) = consumer.pop() {
            samples.push(sample);
        }
        samples
    }

    /// Plays `frames` frames out of the ring, as the output callback does.
    fn hear(consumer: &mut Consumer<f32>, frames: usize) {
        for _ in 0..frames {
            let _played = consumer.pop().expect("the ring holds the queued audio");
        }
    }

    /// The caption the shared state names, as the UI thread would read it.
    fn shown(shared: &Ui) -> String {
        shared
            .caption
            .lock()
            .map_or_else(|_| String::new(), |caption| caption.clone())
    }

    #[test]
    fn the_caption_follows_what_the_device_has_played() {
        let (mut playback, mut consumer) = drained(WIRE_RATE);
        // Audio that is already queued ahead of the captioned sentences.
        playback.enqueue(&[0.; 480]);
        playback.captions.push(playback.queued, "最初の文。".into());
        playback.enqueue(&[0.; 480]);
        playback.captions.push(playback.queued, "次の文。".into());
        playback.enqueue(&[0.; 480]);
        assert!(
            !playback.advance_captions(),
            "the first sentence is still queued"
        );
        assert_eq!(playback.caption(), "");
        hear(&mut consumer, 480);
        assert!(playback.advance_captions());
        assert_eq!(playback.caption(), "最初の文。");
        hear(&mut consumer, 480);
        assert!(playback.advance_captions());
        assert_eq!(playback.caption(), "次の文。");
    }

    #[test]
    fn a_cleared_reply_keeps_no_caption() {
        let (mut playback, mut consumer) = drained(WIRE_RATE);
        playback.captions.push(0, "文。".into());
        playback.enqueue(&[0.; 480]);
        hear(&mut consumer, 480);
        assert!(playback.advance_captions());
        assert_eq!(playback.caption(), "文。");
        playback.clear();
        assert_eq!(playback.caption(), "");
    }

    #[test]
    fn the_sentence_being_heard_is_published_once() {
        let (updates, mut incoming) = updates_channel::channel(8);
        let shared = Arc::new(Ui {
            speaking: AtomicBool::new(false),
            speaker: AtomicBool::new(true),
            companion: Mutex::new(String::new()),
            caption: Mutex::new(String::new()),
        });
        let (playback, mut consumer) = drained(WIRE_RATE);
        let mut player = Player {
            playback,
            shared: Arc::clone(&shared),
            updates,
            speaking: false,
        };
        player.playback.captions.push(0, "聞こえている文。".into());
        player.playback.enqueue(&[0.; 480]);
        hear(&mut consumer, 480);

        player.publish();
        assert_eq!(shown(&shared), "聞こえている文。");
        assert!(matches!(incoming.try_recv(), Ok(Update::Speaking)));
        assert!(matches!(incoming.try_recv(), Ok(Update::Caption)));
        assert!(matches!(
            incoming.try_recv(),
            Err(updates_channel::error::TryRecvError::Empty)
        ));

        // The same sentence playing on is not republished.
        player.publish();
        assert!(matches!(
            incoming.try_recv(),
            Err(updates_channel::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_reply_captioned_with_nothing_publishes_no_caption() {
        let (updates, mut incoming) = updates_channel::channel(8);
        let shared = Arc::new(Ui {
            speaking: AtomicBool::new(false),
            speaker: AtomicBool::new(true),
            companion: Mutex::new(String::new()),
            caption: Mutex::new(String::new()),
        });
        let (playback, mut consumer) = drained(WIRE_RATE);
        let mut player = Player {
            playback,
            shared: Arc::clone(&shared),
            updates,
            speaking: false,
        };
        player.playback.enqueue(&[0.; 480]);
        hear(&mut consumer, 480);

        player.publish();
        assert_eq!(shown(&shared), "");
        assert!(matches!(incoming.try_recv(), Ok(Update::Speaking)));
        assert!(matches!(
            incoming.try_recv(),
            Err(updates_channel::error::TryRecvError::Empty)
        ));
    }

    /// A playback whose ring the test owns, so a drain is observable with no
    /// output device behind it.
    fn drained(rate: u32) -> (Playback, Consumer<f32>) {
        let (producer, consumer) = RingBuffer::new(rate as usize * MAX_QUEUED_SECONDS);
        let mut playback = Playback::new(Arc::new(AvatarFrameState::default()), FarEndBus::new());
        playback.begin("ene", "reply");
        playback.device_rate = rate;
        playback.filter =
            (rate != WIRE_RATE).then(|| StreamingResampler::new(WIRE_RATE, rate).unwrap());
        playback.producer = Some(producer);
        (playback, consumer)
    }

    /// The largest jump between two consecutive rendered samples: a click.
    fn largest_step(rendered: &[f32]) -> f32 {
        rendered
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0., f32::max)
    }

    #[test]
    fn a_starved_output_decays_into_silence_instead_of_stepping_to_zero() {
        let mut declick = Declicker::default();
        let mut rendered = Vec::new();
        for _ in 0..64 {
            rendered.push(declick.render(Some(0.5), 48_000));
        }
        let loud = rendered.len();
        for _ in 0..400 {
            rendered.push(declick.render(None, 48_000));
        }
        assert!(
            largest_step(&rendered) <= 0.05,
            "a click is a step as large as {}",
            largest_step(&rendered)
        );
        let silent = loud
            + rendered[loud..]
                .iter()
                .position(|sample| *sample == 0.)
                .expect("the decay must reach silence");
        assert!(
            silent <= loud + ramp_frames(48_000, RELEASE_MS),
            "the decay reaches exact silence within the ramp"
        );
        let decay = &rendered[loud - 1..=silent];
        assert!(
            decay.windows(2).all(|pair| pair[1] <= pair[0]),
            "the decay must fall: {decay:?}"
        );
        assert!(
            rendered[silent..].iter().all(|sample| *sample == 0.),
            "a dry ring renders exact silence after the decay"
        );
        // The ramp is scaled to the device rate, so a slow device decays longer.
        assert_eq!(
            ramp_frames(48_000, RELEASE_MS),
            2 * ramp_frames(24_000, RELEASE_MS)
        );
    }

    #[test]
    fn samples_returning_after_a_dry_spell_fade_in() {
        let mut declick = Declicker::default();
        let mut rendered = Vec::new();
        for _ in 0..32 {
            rendered.push(declick.render(Some(0.5), 48_000));
        }
        for _ in 0..200 {
            rendered.push(declick.render(None, 48_000));
        }
        let resume = rendered.len();
        for _ in 0..600 {
            rendered.push(declick.render(Some(0.5), 48_000));
        }
        assert!(
            largest_step(&rendered) <= 0.05,
            "a click is a step as large as {}",
            largest_step(&rendered)
        );
        assert!(
            rendered[resume].abs() < 0.01,
            "the first sample back is near silence: {}",
            rendered[resume]
        );
        let ramp = ramp_frames(48_000, ATTACK_MS);
        assert!(
            rendered[resume..resume + ramp]
                .windows(2)
                .all(|pair| pair[1] >= pair[0]),
            "the fade-in must rise"
        );
        assert_eq!(rendered[resume + ramp], 0.5, "the ramp reaches the sample");
    }

    #[test]
    fn a_steady_stream_passes_every_sample_through_unchanged() {
        let mut declick = Declicker::default();
        for step in 0..1_000 {
            let sample = (step as f32 * 0.37).sin() * 0.8;
            assert_eq!(
                declick.render(Some(sample), 48_000),
                sample,
                "an unbroken stream is untouched"
            );
        }
    }

    #[test]
    fn a_low_ring_drains_what_the_converter_is_holding() {
        let (mut playback, mut consumer) = drained(48_000);
        let wire: Vec<f32> = (0..2_048).map(tone).collect();
        let converted = playback.filter.as_mut().unwrap().push(&wire).unwrap();
        playback.enqueue(&converted);
        let expected = wire.len() * 2;
        assert!(
            converted.len() < expected,
            "the rest of the packet waits inside the converter"
        );
        assert!(playback.drain_low().unwrap(), "the tail must be drained");
        let rendered = pop_all(&mut consumer);
        assert_eq!(
            rendered.len(),
            expected,
            "the whole packet reached the ring"
        );
        assert_eq!(
            playback.queued, expected as u64,
            "drained audio counts as queued, so a clear can still name it"
        );
        assert!(
            rendered[converted.len()..]
                .iter()
                .any(|sample| sample.abs() > 0.05),
            "the drained tail carries the end of the sentence"
        );
        assert!(
            !playback.drain_low().unwrap(),
            "a drained converter holds nothing more"
        );
    }

    #[test]
    fn a_ring_that_is_still_fed_leaves_the_converter_alone() {
        let (mut playback, _consumer) = drained(48_000);
        let queued = vec![0.25; low_watermark(48_000)];
        playback.enqueue(&queued);
        let wire: Vec<f32> = (0..2_048).map(tone).collect();
        let converted = playback.filter.as_mut().unwrap().push(&wire).unwrap();
        playback.enqueue(&converted);
        assert!(
            !playback.drain_low().unwrap(),
            "a ring above the watermark keeps streaming through the converter"
        );
    }

    #[test]
    fn draining_and_pushing_again_loses_and_repeats_no_sample() {
        let (mut playback, mut consumer) = drained(48_000);
        let mut fed = 0;
        let mut rendered = Vec::new();
        for len in [2_048, 777, 1_000, 3, 480] {
            let wire: Vec<f32> = (0..len).map(tone).collect();
            let converted = playback.filter.as_mut().unwrap().push(&wire).unwrap();
            playback.enqueue(&converted);
            fed += len;
            // The device plays what is queued, then the tail is drained into it.
            rendered.extend(pop_all(&mut consumer));
            assert!(playback.drain_low().unwrap(), "every packet leaves a tail");
            rendered.extend(pop_all(&mut consumer));
        }
        assert!(
            rendered.len().abs_diff(fed * 2) <= 5,
            "rendered {} against about {}",
            rendered.len(),
            fed * 2
        );
        assert!(
            rendered.iter().filter(|sample| sample.abs() > 0.1).count() > fed,
            "the signal survives the seams"
        );
    }

    #[test]
    fn a_cleared_utterance_has_no_tail_left_to_play() {
        let (mut playback, mut consumer) = drained(48_000);
        let wire: Vec<f32> = (0..2_048).map(tone).collect();
        let converted = playback.filter.as_mut().unwrap().push(&wire).unwrap();
        playback.enqueue(&converted);
        playback.clear();
        assert!(
            !playback.drain_low().unwrap(),
            "the stranded tail of cleared audio must never be played"
        );
        assert_eq!(pop_all(&mut consumer).len(), converted.len());
    }

    #[test]
    fn a_pause_between_packets_no_longer_clicks() {
        let (mut playback, mut consumer) = drained(48_000);
        let mut declick = Declicker::default();
        let mut heard = Vec::new();
        let mut pause = 0;
        // Two sentences of one reply, with the host pausing between them: the
        // reported bug is a click at both ends of that pause.
        for start in [0, 2_048] {
            pause = heard.len();
            let packet = sentence(start, 2_048);
            let converted = playback.filter.as_mut().unwrap().push(&packet).unwrap();
            playback.enqueue(&converted);
            assert!(
                playback.drain_low().unwrap(),
                "the packet's tail is drained"
            );
            // The device plays what is queued, then starves before the next packet.
            let frames = converted.len() + 8_000;
            heard.extend(play(&mut consumer, &mut declick, 48_000, frames));
        }
        assert!(
            largest_step(&heard) <= 0.05,
            "a pause must never step the waveform: {}",
            largest_step(&heard)
        );
        let dry = heard[..pause]
            .iter()
            .rev()
            .take_while(|sample| **sample == 0.)
            .count();
        assert!(dry >= 4_000, "the pause is silence, not a decay: {dry}");
        assert!(
            heard[pause..].iter().any(|sample| sample.abs() > 0.1),
            "the sentence that follows the pause is still heard"
        );
    }
}
