//! Microphone capture: the real-time callback, its worker and VAD framing.

use super::vad::{Block, VadPreset, VoiceGate};
use super::{Amplitude, LIP_GAIN, Meter, Segment, Signal, VoiceEvent};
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
        far: Amplitude,
        vad: VadPreset,
        early_commit: Signal,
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
            vad: Arc::new(AtomicU8::new(vad.encode())),
            far,
            events,
        };
        let stopping: Signal = Arc::new(AtomicBool::new(false));
        let wire = Wire::new(
            signals.clone(),
            VoiceGate::with_preset(false, vad),
            usize::from(config.channels).max(1),
            config.sample_rate,
            Arc::clone(&stopping),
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

/// The processing the worker runs over everything the callback queued.
struct Wire {
    signals: Signals,
    gate: VoiceGate,
    filter: Option<StreamingResampler>,
    highpass: HighPassFilter,
    far: FarEnvelope,
    channels: usize,
    stopping: Signal,
    last: Meter,
    interleaved: Vec<f32>,
}

impl Wire {
    fn new(
        signals: Signals,
        gate: VoiceGate,
        channels: usize,
        rate: u32,
        stopping: Signal,
    ) -> Result<Self> {
        let filter = (rate != VOICE_RATE)
            .then(|| StreamingResampler::new(rate, VOICE_RATE))
            .transpose()?;
        Ok(Self {
            signals,
            gate,
            filter,
            highpass: HighPassFilter::new(),
            far: FarEnvelope::default(),
            channels,
            stopping,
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
        self.gate.set_diagnostic(diagnostic);
        self.gate
            .set_preset(VadPreset::decode(self.signals.vad.load(Ordering::Relaxed)));

        let mut segments = Vec::new();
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
            let _closed = self.signals.events.send(VoiceEvent::Segment(segment));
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
        let level = if samples.is_empty() {
            mono_rms
        } else {
            energy(&samples).sqrt()
        };
        let elapsed = samples.len() as f32 / VOICE_RATE as f32;
        let far = self.far.update(self.far_rms(), elapsed);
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
    use crate::sound::vad::VAD_FRAME_SAMPLES;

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
        let signals = Signals {
            held: Arc::new(AtomicBool::new(false)),
            automatic: Arc::new(AtomicBool::new(false)),
            diagnostic: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            early_commit: Arc::new(AtomicBool::new(false)),
            vad: Arc::new(AtomicU8::new(VadPreset::default().encode())),
            far: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            events,
        };
        let mut wire = Wire::new(
            signals,
            VoiceGate::with_preset(false, VadPreset::default()),
            2,
            VOICE_RATE,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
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
        let frame_secs = VAD_FRAME_SAMPLES as f32 / VOICE_RATE as f32;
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
        let signals = Signals {
            held: Arc::new(AtomicBool::new(false)),
            automatic: Arc::new(AtomicBool::new(false)),
            diagnostic: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            early_commit: Arc::new(AtomicBool::new(false)),
            vad: Arc::new(AtomicU8::new(VadPreset::default().encode())),
            far: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            events: mpsc::unbounded_channel().0,
        };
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
}
