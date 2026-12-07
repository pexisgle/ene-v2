//! Microphone capture: the real-time callback, its worker and VAD framing.

use super::aec::EchoCanceller;
use super::model_assets::VoiceModelWiring;
use super::smart_turn::SmartTurnWorker;
use super::vad::{Block, VadPreset, VoiceGate};
use super::{Amplitude, FarEndBus, LIP_GAIN, Meter, Segment, Signal, VoiceEvent};
use anyhow::{Context, Result};
use cpal::{
    FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::pcm::{StreamingResampler, VOICE_RATE};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::mpsc;

/// The high-pass corner that removes the DC offset and the room's rumble.
const HIGHPASS_HZ: f32 = 80.0;
/// The far-end envelope's release time constant, in seconds.
const ECHO_RELEASE: f32 = 0.25;
/// Keeps the reported meter in the 0..100 range.
const LEVEL_SCALE: f32 = 100.0;
/// A level move smaller than this is not worth a UI repaint.
const LEVEL_STEP: u32 = 2;
/// About a second of 48 kHz stereo audio the callback may queue for the worker.
const RING_SAMPLES: usize = 1 << 17;
/// How many interleaved samples the worker takes out of the ring at a time.
const DRAIN_SAMPLES: usize = 8192;
/// How long the worker idles while the callback has nothing queued.
const IDLE: Duration = Duration::from_millis(2);

/// The microphone, its control flags and the worker that frames utterances.
///
/// The cpal callback only converts samples and pushes them into a lock-free
/// ring buffer; mixing, rate conversion and the detector run on the worker.
pub(crate) struct Capture {
    stream: Option<cpal::Stream>,
    worker: Option<JoinHandle<()>>,
    pub signals: Signals,
    stopping: Signal,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.signals.held.store(false, Ordering::Relaxed);
        self.signals.automatic.store(false, Ordering::Relaxed);
        self.signals.diagnostic.store(false, Ordering::Relaxed);
        self.signals.cancelled.store(false, Ordering::Relaxed);
        self.stopping.store(true, Ordering::Relaxed);
        // The callback owns the ring's producer, so the stream stops first and
        // the worker then drains what is left before it is joined.
        drop(self.stream.take());
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::warn!("the microphone worker panicked");
        }
        let _closed = self
            .signals
            .events
            .send(VoiceEvent::State(Meter::default()));
    }
}

impl Capture {
    pub(crate) fn open(
        far_end: FarEndBus,
        far: Amplitude,
        vad: VadPreset,
        early_commit: Signal,
        models: VoiceModelWiring,
        events: mpsc::UnboundedSender<VoiceEvent>,
    ) -> Result<Self> {
        let device = cpal::default_host()
            .default_input_device()
            .context("no microphone")?;
        let format = device.default_input_config()?;
        let config = format.config();
        let signals = Signals {
            held: Arc::new(AtomicBool::new(false)),
            automatic: Arc::new(AtomicBool::new(false)),
            diagnostic: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            early_commit,
            aec_enabled: Arc::new(AtomicBool::new(vad.aec_enabled)),
            vad: Arc::new(AtomicU8::new(vad.encode())),
            far,
            events,
        };
        let stopping: Signal = Arc::new(AtomicBool::new(false));
        let wire = Wire::new(
            signals.clone(),
            VoiceGate::with_preset(false, vad),
            Stream {
                channels: usize::from(config.channels).max(1),
                rate: config.sample_rate,
            },
            Arc::clone(&stopping),
            far_end,
            models,
        )?;
        let (producer, consumer) = RingBuffer::new(RING_SAMPLES);
        let stream = build(
            &device,
            &config,
            format.sample_format(),
            producer,
            signals.events.clone(),
        )?;
        let worker = thread::Builder::new()
            .name("ene-capture".into())
            .spawn(move || wire.run(consumer))?;
        stream.play()?;
        let _closed = signals.events.send(VoiceEvent::Ready);
        Ok(Self {
            stream: Some(stream),
            worker: Some(worker),
            signals,
            stopping,
        })
    }

    pub(crate) fn cancel(&self) {
        self.signals.cancelled.store(true, Ordering::Relaxed);
        self.signals.held.store(false, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub(crate) struct Signals {
    pub held: Signal,
    pub automatic: Signal,
    pub diagnostic: Signal,
    pub muted: Signal,
    cancelled: Signal,
    /// Set by the recognizer when it already knows where the turn ends, so the
    /// gate can commit at the next reported pause instead of the hangover.
    pub early_commit: Signal,
    /// Whether the echo canceller cleans the microphone before the detector.
    pub aec_enabled: Signal,
    /// The packed [`VadPreset`] the worker picks up on its next block.
    vad: Arc<AtomicU8>,
    far: Amplitude,
    events: mpsc::UnboundedSender<VoiceEvent>,
}

impl Signals {
    pub(crate) fn set_vad(&self, preset: VadPreset) {
        self.vad.store(preset.encode(), Ordering::Relaxed);
    }
}

/// The input stream's channel count and sample rate.
#[derive(Clone, Copy)]
struct Stream {
    channels: usize,
    rate: u32,
}

/// The processing the worker runs over everything the callback queued.
struct Wire {
    signals: Signals,
    gate: VoiceGate,
    filter: Option<StreamingResampler>,
    highpass: HighPassFilter,
    far: FarEnvelope,
    /// The speaker's reference: which stream is playing and what it rendered.
    far_end: FarEndBus,
    /// The generation of the render stream the worker drains.
    far_generation: u64,
    /// The stream the playback worker published, once it is taken.
    far_rx: Option<(u32, Consumer<f32>)>,
    /// Converts the rendered reference onto the 16 kHz clock, when needed.
    far_filter: Option<StreamingResampler>,
    /// Removes the speaker's echo, so the user can barge in over a reply.
    aec: EchoCanceller,
    channels: usize,
    stopping: Signal,
    /// The slot the background loader fills with the pinned voice models.
    models: VoiceModelWiring,
    /// The dedicated thread that evaluates end-of-turn pauses, once loaded.
    turn: Option<SmartTurnWorker>,
    last: Meter,
    interleaved: Vec<f32>,
}

impl Wire {
    fn new(
        signals: Signals,
        gate: VoiceGate,
        stream: Stream,
        stopping: Signal,
        far_end: FarEndBus,
        models: VoiceModelWiring,
    ) -> Result<Self> {
        let filter = (stream.rate != VOICE_RATE)
            .then(|| StreamingResampler::new(stream.rate, VOICE_RATE))
            .transpose()?;
        Ok(Self {
            signals,
            gate,
            filter,
            highpass: HighPassFilter::new(),
            far: FarEnvelope::default(),
            far_end,
            far_generation: 0,
            far_rx: None,
            far_filter: None,
            aec: EchoCanceller::new(),
            channels: stream.channels,
            stopping,
            models,
            turn: None,
            last: Meter::default(),
            interleaved: Vec::with_capacity(DRAIN_SAMPLES),
        })
    }

    /// Drains the callback's ring buffer until the capture is dropped.
    fn run(mut self, mut consumer: Consumer<f32>) {
        loop {
            let stopping = self.stopping.load(Ordering::Relaxed);
            let mut drained = 0;
            while drained < DRAIN_SAMPLES {
                let Ok(sample) = consumer.pop() else { break };
                self.interleaved.push(sample);
                drained += 1;
            }
            if !self.interleaved.is_empty() {
                self.frames();
            }
            if stopping {
                break;
            }
            if drained == 0 {
                thread::sleep(IDLE);
            }
        }
    }

    /// Processes whole channel frames, keeping a split frame for the next drain.
    fn frames(&mut self) {
        let whole = self.interleaved.len() / self.channels * self.channels;
        if whole == 0 {
            return;
        }
        let mut interleaved = std::mem::take(&mut self.interleaved);
        self.push(&interleaved[..whole]);
        let rest = interleaved.len() - whole;
        interleaved.copy_within(whole.., 0);
        interleaved.truncate(rest);
        self.interleaved = interleaved;
    }

    fn push(&mut self, buffer: &[f32]) {
        let hold = self.signals.held.load(Ordering::Relaxed);
        let automatic = self.signals.automatic.load(Ordering::Relaxed);
        let diagnostic = self.signals.diagnostic.load(Ordering::Relaxed);
        let muted = self.signals.muted.load(Ordering::Relaxed);
        let cancelled = self.signals.cancelled.swap(false, Ordering::Relaxed);
        // A hint names one pause, so it is consumed here: a stale one must never
        // end the next utterance.
        let early_commit = self.signals.early_commit.swap(false, Ordering::Relaxed);
        let preset = VadPreset::decode(self.signals.vad.load(Ordering::Relaxed));
        self.gate.set_diagnostic(diagnostic);
        self.gate.set_preset(preset);
        // The canceller follows the preset, so the toggle lands without a
        // reopen of the microphone.
        self.signals
            .aec_enabled
            .store(preset.aec_enabled, Ordering::Relaxed);
        let aec_enabled = preset.aec_enabled;
        self.install_models();
        self.drain_far(aec_enabled);

        let mut segments = Vec::new();
        self.collect_turn_results(&mut segments);
        let mut level = 0;
        if cancelled {
            self.gate.discard();
            segments.push(Segment::Cancel);
        } else if muted {
            if self.gate.active() {
                segments.push(Segment::Cancel);
            }
            self.gate.discard();
            self.reset();
        } else if !(hold || automatic || self.gate.active()) {
            self.gate.discard();
            self.reset();
        } else {
            level = self.listen(buffer, hold, automatic, early_commit, &mut segments);
        }
        self.report(Meter {
            level,
            held: hold,
            automatic,
            diagnostic,
            muted,
            gate: self.gate.active(),
        });
        for segment in segments {
            self.deliver(segment);
        }
    }

    /// Forwards one segment, routing an end-of-turn evaluation to its thread.
    fn deliver(&mut self, segment: Segment) {
        match segment {
            Segment::TurnEval { generation, audio } => {
                if let Some(worker) = &self.turn {
                    worker.submit(generation, audio);
                }
            }
            other => {
                let _closed = self.signals.events.send(VoiceEvent::Segment(other));
            }
        }
    }

    /// Installs the engines the background loader published, once they verify.
    ///
    /// The loader built the sessions off the audio path, so this only swaps
    /// them in: the gate queues its own detector until the current utterance
    /// finishes, and the verdict thread starts serving right away.
    fn install_models(&mut self) {
        if !self.models.ready.load(Ordering::Relaxed) {
            return;
        }
        let Some(loaded) = self.models.slot.lock().take() else {
            return;
        };
        self.gate.swap_detector(loaded.vad);
        self.gate.set_smart_turn_available(true);
        self.turn = Some(SmartTurnWorker::from_detector(loaded.turn));
        let _closed = self
            .signals
            .events
            .send(VoiceEvent::EngineStatus(loaded.label));
    }

    /// Applies every verdict the end-of-turn thread finished since the last
    /// block; polling never blocks the capture worker.
    fn collect_turn_results(&mut self, segments: &mut Vec<Segment>) {
        let Some(worker) = &self.turn else {
            return;
        };
        let mut results = Vec::new();
        while let Some(result) = worker.poll() {
            results.push(result);
        }
        for result in results {
            self.gate
                .on_turn_result(result.generation, result.prediction, segments);
        }
    }

    /// Converts one block, filters it and feeds the gate; returns the meter level.
    fn listen(
        &mut self,
        buffer: &[f32],
        hold: bool,
        automatic: bool,
        early_commit: bool,
        segments: &mut Vec<Segment>,
    ) -> u32 {
        let mono = mixdown(buffer, self.channels);
        let mono_rms = energy(&mono).sqrt();
        let converted = match self.filter.as_mut() {
            Some(filter) => filter.push(&mono),
            None => Ok(mono),
        };
        let mut samples = match converted {
            Ok(samples) => samples,
            Err(error) => {
                tracing::warn!(%error, "microphone conversion failed");
                segments.clear();
                self.gate.discard();
                self.reset();
                return 0;
            }
        };
        self.highpass.apply(&mut samples);
        // The canceller has learned the room's echo path, so the cleaned speech
        // barges in over a playing reply instead of waiting for its silence.
        let aec_enabled = self.signals.aec_enabled.load(Ordering::Relaxed);
        if aec_enabled {
            samples = self.aec.process_capture(&samples);
        }
        let level = if samples.is_empty() {
            mono_rms
        } else {
            energy(&samples).sqrt()
        };
        let elapsed = samples.len() as f32 / VOICE_RATE as f32;
        let far = if aec_enabled {
            0.0
        } else {
            self.far.update(self.far_rms(), elapsed)
        };
        self.gate.push(
            Block {
                samples: &samples,
                hold,
                automatic,
                far,
                early_commit,
            },
            segments,
        );
        meter(level)
    }

    /// Feeds the canceller everything the speaker rendered since the last
    /// block, taking a newly published stream or a reset when they arrive.
    fn drain_far(&mut self, aec_enabled: bool) {
        if self.far_end.take_reset() {
            // Cleared audio never reached the room, so its queued reference
            // must not become echo the canceller keeps hunting for.
            self.aec.reset();
            if let Some(filter) = self.far_filter.as_mut() {
                filter.reset();
            }
            if let Some((_, consumer)) = self.far_rx.as_mut() {
                while consumer.pop().is_ok() {}
            }
        }
        let generation = self.far_end.generation();
        if generation != self.far_generation {
            self.far_generation = generation;
            self.adopt_far();
        }
        let Some((_, consumer)) = self.far_rx.as_mut() else {
            return;
        };
        let mut rendered = Vec::new();
        while let Ok(sample) = consumer.pop() {
            rendered.push(sample);
        }
        if !aec_enabled {
            // The reference is only drained so a canceller enabled later does
            // not learn from render audio that is already stale.
            return;
        }
        let reference = match self.far_filter.as_mut() {
            Some(filter) => match filter.push(&rendered) {
                Ok(converted) => converted,
                Err(error) => {
                    tracing::warn!(%error, "the far-end conversion failed");
                    return;
                }
            },
            None => rendered,
        };
        self.aec.feed_render(&reference);
    }

    /// Takes the stream the playback worker published, with its converter.
    fn adopt_far(&mut self) {
        let Some((rate, consumer)) = self.far_end.take() else {
            return;
        };
        let filter = (rate != VOICE_RATE)
            .then(|| StreamingResampler::new(rate, VOICE_RATE))
            .transpose();
        match filter {
            Ok(filter) => {
                self.far_filter = filter;
                self.far_rx = Some((rate, consumer));
            }
            Err(error) => {
                // Without a converter the reference runs on the wrong clock,
                // so it is dropped rather than mislead the canceller.
                tracing::warn!(%error, "the far-end stream was discarded");
                self.far_rx = None;
                self.far_filter = None;
            }
        }
    }

    fn far_rms(&self) -> f32 {
        f32::from_bits(self.signals.far.load(Ordering::Relaxed)) / LIP_GAIN
    }

    fn reset(&mut self) {
        if let Some(filter) = self.filter.as_mut() {
            filter.reset();
        }
        self.highpass.reset();
        self.far.reset();
    }

    /// Forwards the meter only when it moved enough to be visible.
    fn report(&mut self, meter: Meter) {
        if !meter_changed(self.last, meter) {
            return;
        }
        self.last = meter;
        let _closed = self.signals.events.send(VoiceEvent::State(meter));
    }
}

/// A first-order high-pass filter: the DC offset a microphone pre-amp adds and
/// the rumble below speech both inflate the RMS without carrying any voice.
struct HighPassFilter {
    alpha: f32,
    prev_in: f32,
    prev_out: f32,
}

impl HighPassFilter {
    fn new() -> Self {
        Self {
            alpha: 1.0 / (1.0 + std::f32::consts::TAU * HIGHPASS_HZ / VOICE_RATE as f32),
            prev_in: 0.0,
            prev_out: 0.0,
        }
    }

    fn reset(&mut self) {
        self.prev_in = 0.0;
        self.prev_out = 0.0;
    }

    fn apply(&mut self, samples: &mut [f32]) {
        for sample in samples.iter_mut() {
            let input = if sample.is_finite() { *sample } else { 0.0 };
            let output = self.alpha * (self.prev_out + input - self.prev_in);
            self.prev_in = input;
            self.prev_out = if output.is_finite() { output } else { 0.0 };
            *sample = self.prev_out;
        }
    }
}

/// A decaying far-end level, so a brief consonant dip in the speaker output
/// does not make the room look quiet and open the gate on the echo.
#[derive(Debug, Default)]
struct FarEnvelope {
    value: f32,
}

impl FarEnvelope {
    fn reset(&mut self) {
        self.value = 0.0;
    }

    /// Returns the envelope after `far` attacked it and `elapsed` seconds decayed it.
    fn update(&mut self, far: f32, elapsed: f32) -> f32 {
        if far >= self.value {
            self.value = far;
        } else {
            self.value *= (-elapsed / ECHO_RELEASE).exp();
            if self.value < 1e-6 {
                self.value = 0.0;
            }
        }
        if !self.value.is_finite() {
            self.value = 0.0;
        }
        self.value
    }
}

/// Starts a stream whose callback only converts samples and fills the ring.
fn build(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    producer: Producer<f32>,
    events: mpsc::UnboundedSender<VoiceEvent>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => input::<f32>(device, config, producer, events),
        SampleFormat::I16 => input::<i16>(device, config, producer, events),
        SampleFormat::I32 => input::<i32>(device, config, producer, events),
        SampleFormat::F64 => input::<f64>(device, config, producer, events),
        SampleFormat::U16 => input::<u16>(device, config, producer, events),
        _ => anyhow::bail!("the microphone format is unsupported"),
    }
}

fn input<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut producer: Producer<f32>,
    events: mpsc::UnboundedSender<VoiceEvent>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels).max(1);
    Ok(device.build_input_stream(
        *config,
        move |buffer: &[T], _| {
            for frame in buffer.chunks(channels) {
                // A half-pushed frame would shift the channel alignment for good.
                if producer.slots() < frame.len() {
                    return;
                }
                for sample in frame {
                    if producer.push((*sample).to_sample::<f32>()).is_err() {
                        return;
                    }
                }
            }
        },
        move |error| {
            tracing::warn!(%error, "the microphone stream failed");
            let _closed = events.send(VoiceEvent::Failed(error.to_string()));
        },
        None,
    )?)
}

fn meter_changed(previous: Meter, next: Meter) -> bool {
    (Meter {
        level: previous.level,
        ..next
    }) != previous
        || next.level.abs_diff(previous.level) >= LEVEL_STEP
}

fn mixdown(buffer: &[f32], channels: usize) -> Vec<f32> {
    let mut mono = Vec::with_capacity(buffer.len() / channels + 1);
    for frame in buffer.chunks(channels) {
        let sum: f32 = frame.iter().sum();
        let value = sum / frame.len().max(1) as f32;
        mono.push(if value.is_finite() { value } else { 0. });
    }
    mono
}

fn energy(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.;
    }
    samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32
}

fn meter(rms: f32) -> u32 {
    (rms.clamp(0., 1.) * LEVEL_SCALE).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::Segment;
    use crate::sound::model_assets::LoadedVoiceModels;
    use crate::sound::model_assets::voice_model_wiring;
    use crate::sound::smart_turn::TurnDetector;
    use crate::sound::smart_turn::TurnPrediction;
    use crate::sound::vad_engine::{EARSHOT_FRAME_SAMPLES, VadDetector};

    /// A detector that scores by level and frames 512-sample windows.
    struct MockVad;

    impl VadDetector for MockVad {
        fn frame_samples(&self) -> usize {
            512
        }

        fn predict(&mut self, frame: &[f32]) -> f32 {
            if energy(frame).sqrt() > 0.01 {
                1.0
            } else {
                0.0
            }
        }

        fn reset(&mut self) {}
    }

    /// A turn detector whose verdict is fixed, so the flow is deterministic.
    struct MockTurn;

    impl TurnDetector for MockTurn {
        fn predict_end_of_turn(&mut self, _audio_16k: &[f32]) -> anyhow::Result<TurnPrediction> {
            Ok(TurnPrediction {
                probability: 1.0,
                latency_ms: 42,
            })
        }
    }

    fn test_signals(events: mpsc::UnboundedSender<VoiceEvent>) -> Signals {
        Signals {
            held: Arc::new(AtomicBool::new(false)),
            automatic: Arc::new(AtomicBool::new(false)),
            diagnostic: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            early_commit: Arc::new(AtomicBool::new(false)),
            aec_enabled: Arc::new(AtomicBool::new(true)),
            vad: Arc::new(AtomicU8::new(VadPreset::default().encode())),
            far: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            events,
        }
    }

    fn test_wire(events: mpsc::UnboundedSender<VoiceEvent>, models: VoiceModelWiring) -> Wire {
        Wire::new(
            test_signals(events),
            VoiceGate::with_preset(false, VadPreset::default()),
            Stream {
                channels: 2,
                rate: VOICE_RATE,
            },
            Arc::new(AtomicBool::new(false)),
            FarEndBus::new(),
            models,
        )
        .unwrap()
    }

    #[test]
    fn stereo_channels_are_averaged_into_one_mono_stream() {
        let left = [0.5f32, -0.5, 0.25];
        let right = [0.1f32, 0.1, -0.25];
        let interleaved = left
            .iter()
            .zip(right.iter())
            .flat_map(|(left, right)| [*left, *right])
            .collect::<Vec<f32>>();
        let mono = mixdown(&interleaved, 2);
        assert_eq!(mono.len(), 3);
        assert!((mono[0] - 0.3).abs() < 1e-6);
        assert!((mono[1] + 0.2).abs() < 1e-6);
        assert!(mono[2].abs() < 1e-6);
        assert_eq!(mixdown(&[f32::NAN], 1), vec![0.0]);
    }

    #[test]
    fn one_level_of_jitter_is_ignored_but_gate_changes_are_reported() {
        let before = Meter::default();
        let next = Meter { level: 1, ..before };
        assert!(!meter_changed(before, next));
        assert!(meter_changed(before, Meter { level: 2, ..before }));
        assert!(meter_changed(before, Meter { gate: true, ..next }));
    }

    #[test]
    fn the_meter_is_a_percentage_of_the_rms() {
        assert_eq!(meter(0.0), 0);
        assert_eq!(meter(0.1), 10);
        assert_eq!(meter(1.0), 100);
        assert_eq!(meter(4.0), 100);
    }

    #[test]
    fn the_worker_keeps_a_split_channel_frame_for_the_next_drain() {
        let (events, _reported) = mpsc::unbounded_channel();
        let models = voice_model_wiring();
        let mut wire = test_wire(events, models);
        wire.interleaved.extend_from_slice(&[0.1, 0.2, 0.3]);
        wire.frames();
        assert_eq!(wire.interleaved, vec![0.3]);
        wire.interleaved.extend_from_slice(&[0.4, 0.5]);
        wire.frames();
        assert_eq!(wire.interleaved, vec![0.5]);
    }

    #[test]
    fn the_high_pass_filter_removes_a_dc_offset() {
        let mut filter = HighPassFilter::new();
        let mut samples = vec![0.5; VOICE_RATE as usize];
        filter.apply(&mut samples);
        let settled = &samples[VOICE_RATE as usize / 10..];
        let mean = settled.iter().sum::<f32>() / settled.len() as f32;
        assert!(mean.abs() < 1e-3, "a DC offset must decay away: {mean}");
    }

    #[test]
    fn the_high_pass_filter_passes_speech_band_tones() {
        let mut filter = HighPassFilter::new();
        let mut samples = (0..VOICE_RATE as usize)
            .map(|index| {
                let phase = std::f32::consts::TAU * 220.0 * index as f32 / VOICE_RATE as f32;
                phase.sin() * 0.5
            })
            .collect::<Vec<f32>>();
        filter.apply(&mut samples);
        let settled = &samples[VOICE_RATE as usize / 10..];
        let rms = energy(settled).sqrt();
        assert!(
            (0.3..0.36).contains(&rms),
            "220 Hz keeps its level, unlike the DC bin: {rms}"
        );
    }

    #[test]
    fn the_far_envelope_holds_through_a_dip_and_decays() {
        let frame_secs = EARSHOT_FRAME_SAMPLES as f32 / VOICE_RATE as f32;
        let mut envelope = FarEnvelope::default();
        assert!(
            (envelope.update(0.05, frame_secs) - 0.05).abs() < 1e-6,
            "the attack is instant"
        );
        let held = envelope.update(0.0, frame_secs);
        assert!(
            held > 0.045,
            "one silent frame barely drops the echo: {held}"
        );
        for _ in 0..15 {
            envelope.update(0.0, frame_secs);
        }
        let quarter = envelope.update(0.0, 0.0);
        assert!(
            (0.015..0.021).contains(&quarter),
            "250 ms of release leaves about a third: {quarter}"
        );
        for _ in 0..500 {
            envelope.update(0.0, frame_secs);
        }
        assert!(
            envelope.update(0.0, 0.0) < 1e-6,
            "the envelope reaches zero"
        );
    }

    #[test]
    fn a_preset_change_reaches_the_worker_through_the_signal() {
        let (events, _reported) = mpsc::unbounded_channel();
        let signals = test_signals(events);
        let louder = VadPreset {
            sensitivity: crate::sound::VadSensitivity::High,
            ..VadPreset::default()
        };
        signals.set_vad(louder);
        assert_eq!(
            VadPreset::decode(signals.vad.load(Ordering::Relaxed)),
            louder
        );
    }

    #[test]
    fn the_aec_toggle_follows_the_preset_without_a_reopen() {
        let (events, _reported) = mpsc::unbounded_channel();
        let models = voice_model_wiring();
        let mut wire = test_wire(events, models);
        let quiet = VadPreset {
            aec_enabled: false,
            ..VadPreset::default()
        };
        wire.signals.set_vad(quiet);
        assert!(wire.signals.aec_enabled.load(Ordering::Relaxed));
        wire.interleaved.extend_from_slice(&[0.0; 4]);
        wire.frames();
        assert!(
            !wire.signals.aec_enabled.load(Ordering::Relaxed),
            "the preset's canceller flag reaches the worker"
        );
    }

    #[test]
    fn the_worker_installs_the_models_once_they_verify() {
        let (events, mut reported) = mpsc::unbounded_channel();
        let models = voice_model_wiring();
        let mut wire = test_wire(events, models.clone());
        assert_eq!(
            wire.gate.frame_samples(),
            EARSHOT_FRAME_SAMPLES,
            "the gate starts on the bundled detector"
        );
        wire.interleaved.extend_from_slice(&[0.0; 4]);
        wire.frames();
        assert!(wire.turn.is_none());
        *models.slot.lock() = Some(LoadedVoiceModels {
            vad: Box::new(MockVad),
            turn: Box::new(MockTurn),
            label: "test engine".to_owned(),
        });
        models.ready.store(true, Ordering::Relaxed);
        wire.interleaved.extend_from_slice(&[0.0; 4]);
        wire.frames();
        assert_eq!(
            wire.gate.frame_samples(),
            512,
            "the verified models are hot-swapped in"
        );
        assert!(wire.turn.is_some(), "the verdict thread is serving");
        assert!(matches!(
            reported.try_recv(),
            Ok(VoiceEvent::EngineStatus(label)) if label == "test engine"
        ));
        // The slot is drained, so a later block installs nothing again.
        wire.interleaved.extend_from_slice(&[0.0; 4]);
        wire.frames();
        assert!(matches!(
            reported.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn an_installed_engine_evaluates_and_commits_the_pause() {
        let (events, mut reported) = mpsc::unbounded_channel();
        let models = voice_model_wiring();
        let mut wire = test_wire(events, models.clone());
        *models.slot.lock() = Some(LoadedVoiceModels {
            vad: Box::new(MockVad),
            turn: Box::new(MockTurn),
            label: "test engine".to_owned(),
        });
        models.ready.store(true, Ordering::Relaxed);
        wire.signals.automatic.store(true, Ordering::Relaxed);
        // Speech, then the pause that queues an evaluation.
        let speech: Vec<f32> = (0..VOICE_RATE as usize)
            .map(|index| {
                let time = index as f32 / VOICE_RATE as f32;
                let syllable = (std::f32::consts::TAU * 4.0 * time).sin().abs();
                ((std::f32::consts::TAU * 220.0 * time).sin() * 0.5
                    + (std::f32::consts::TAU * 440.0 * time).sin() * 0.3
                    + (std::f32::consts::TAU * 880.0 * time).sin() * 0.2)
                    * 0.3
                    * syllable
            })
            .collect();
        wire.interleaved.extend_from_slice(&speech);
        wire.interleaved.extend(&[0.0; VOICE_RATE as usize]);
        wire.frames();
        // The evaluation was submitted; the mock worker answers a few
        // milliseconds later, so later blocks poll until its verdict lands.
        let mut committed = None;
        for _ in 0..250 {
            wire.interleaved.extend(&[0.0; 1_024]);
            wire.frames();
            while let Ok(event) = reported.try_recv() {
                if let VoiceEvent::Segment(Segment::Commit { turn_detect_ms, .. }) = event {
                    committed = Some(turn_detect_ms);
                }
            }
            if committed.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        assert_eq!(
            committed,
            Some(42),
            "the mock verdict ends the utterance with its latency"
        );
    }
}
