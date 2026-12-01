//! Microphone capture: mixing down, wire-rate conversion and VAD framing.

use super::pcm::StreamingResampler;
use super::vad::VoiceGate;
use super::{Amplitude, Meter, Segment, Signal, VoiceEvent};
use anyhow::{Context, Result};
use cpal::{
    FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::pcm::WIRE_RATE;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

/// Far-end level above which the microphone needs a stronger barge-in.
const FAR_FLOOR: f32 = 0.008;
/// How much louder the near end must be to interrupt the speaker.
const BARGE_FACTOR: f32 = 1.8;
/// How loud the near end must be at all to interrupt the speaker.
const BARGE_RMS: f32 = 0.06;
/// Keeps the reported meter in the 0..100 range.
const LEVEL_SCALE: f32 = 100.0;
/// The lip driver's gain, mirrored so far-end energy is compared on one scale.
const LIP_GAIN: f32 = 5.0;
/// A level move smaller than this is not worth a UI repaint.
const LEVEL_STEP: u32 = 2;

/// The microphone, its control flags and the event channel to the network task.
pub(crate) struct Capture {
    _stream: cpal::Stream,
    pub held: Signal,
    pub automatic: Signal,
    pub diagnostic: Signal,
    pub muted: Signal,
    cancelled: Signal,
    events: mpsc::UnboundedSender<VoiceEvent>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.held.store(false, Ordering::Relaxed);
        self.automatic.store(false, Ordering::Relaxed);
        self.diagnostic.store(false, Ordering::Relaxed);
        let _closed = self.events.send(VoiceEvent::State(Meter::default()));
    }
}

impl Capture {
    pub(crate) fn open(far: Amplitude, events: mpsc::UnboundedSender<VoiceEvent>) -> Result<Self> {
        let device = cpal::default_host()
            .default_input_device()
            .context("no microphone")?;
        let reporter = events.clone();
        let format = device.default_input_config()?;
        let config = format.config();
        let gate = VoiceGate::new(false)?;
        let signals = Signals {
            held: Arc::new(AtomicBool::new(false)),
            automatic: Arc::new(AtomicBool::new(false)),
            diagnostic: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            far,
            events,
        };
        let stream = match format.sample_format() {
            SampleFormat::F32 => input::<f32>(&device, &config, signals.clone(), gate),
            SampleFormat::I16 => input::<i16>(&device, &config, signals.clone(), gate),
            SampleFormat::U16 => input::<u16>(&device, &config, signals.clone(), gate),
            _ => anyhow::bail!("the microphone format is unsupported"),
        }?;
        stream.play()?;
        let _closed = reporter.send(VoiceEvent::Ready);
        Ok(Self {
            _stream: stream,
            held: signals.held,
            automatic: signals.automatic,
            diagnostic: signals.diagnostic,
            muted: signals.muted,
            cancelled: signals.cancelled,
            events: reporter,
        })
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.held.store(false, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct Signals {
    held: Signal,
    automatic: Signal,
    diagnostic: Signal,
    muted: Signal,
    cancelled: Signal,
    far: Amplitude,
    events: mpsc::UnboundedSender<VoiceEvent>,
}

/// The per-buffer state the audio callback carries.
struct Wire {
    signals: Signals,
    gate: VoiceGate,
    filter: Option<StreamingResampler>,
    last: Meter,
}

fn input<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    signals: Signals,
    gate: VoiceGate,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels).max(1);
    let rate = config.sample_rate;
    let filter = (rate != WIRE_RATE)
        .then(|| StreamingResampler::new(rate, WIRE_RATE))
        .transpose()?;
    let errors = signals.events.clone();
    let mut wire = Wire {
        signals,
        gate,
        filter,
        last: Meter::default(),
    };
    Ok(device.build_input_stream(
        *config,
        move |buffer: &[T], _| wire.push(buffer, channels),
        move |error| {
            tracing::warn!(%error, "the microphone stream failed");
            let _closed = errors.send(VoiceEvent::Failed(error.to_string()));
        },
        None,
    )?)
}

impl Wire {
    fn push<T>(&mut self, buffer: &[T], channels: usize)
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let hold = self.signals.held.load(Ordering::Relaxed);
        let automatic = self.signals.automatic.load(Ordering::Relaxed);
        let diagnostic = self.signals.diagnostic.load(Ordering::Relaxed);
        let muted = self.signals.muted.load(Ordering::Relaxed);
        let cancelled = self.signals.cancelled.swap(false, Ordering::Relaxed);
        self.gate.set_diagnostic(diagnostic);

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
            level = self.listen(buffer, channels, hold, automatic, &mut segments);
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

    /// Converts one buffer and feeds the gate; returns the meter level.
    fn listen<T>(
        &mut self,
        buffer: &[T],
        channels: usize,
        hold: bool,
        automatic: bool,
        segments: &mut Vec<Segment>,
    ) -> u32
    where
        T: SizedSample,
        f32: FromSample<T>,
    {
        let mono = mixdown(buffer, channels);
        let rms = energy(&mono).sqrt();
        let far = self.far_rms();
        let barge = rms > BARGE_RMS.max(far * BARGE_FACTOR);
        let auto = automatic && (hold || self.gate.active() || far <= FAR_FLOOR || barge);
        let wire = match self.filter.as_mut() {
            Some(filter) => filter.push(&mono),
            None => Ok(mono),
        };
        match wire {
            Ok(samples) => {
                if let Err(error) = self.gate.push(&samples, hold, auto, segments) {
                    tracing::warn!(%error, "microphone conversion failed");
                    segments.clear();
                    self.gate.discard();
                    self.reset();
                    return 0;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "microphone conversion failed");
                self.gate.discard();
                self.reset();
                return 0;
            }
        }
        meter(rms)
    }

    fn far_rms(&self) -> f32 {
        f32::from_bits(self.signals.far.load(Ordering::Relaxed)) / LIP_GAIN
    }

    fn reset(&mut self) {
        if let Some(filter) = self.filter.as_mut() {
            filter.reset();
        }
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

fn meter_changed(previous: Meter, next: Meter) -> bool {
    (Meter {
        level: previous.level,
        ..next
    }) != previous
        || next.level.abs_diff(previous.level) >= LEVEL_STEP
}

fn mixdown<T>(buffer: &[T], channels: usize) -> Vec<f32>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut mono = Vec::with_capacity(buffer.len() / channels + 1);
    for frame in buffer.chunks(channels) {
        let sum: f32 = frame
            .iter()
            .map(|sample| (*sample).to_sample::<f32>())
            .sum();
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
}
