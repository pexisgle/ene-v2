//! Microphone capture: the real-time callback, its worker and VAD framing.

use super::vad::VoiceGate;
use super::{Amplitude, LIP_GAIN, Meter, Segment, Signal, VoiceEvent};
use anyhow::{Context, Result};
use cpal::{
    FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::pcm::{StreamingResampler, WIRE_RATE};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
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
    pub held: Signal,
    pub automatic: Signal,
    pub diagnostic: Signal,
    pub muted: Signal,
    cancelled: Signal,
    stopping: Signal,
    events: mpsc::UnboundedSender<VoiceEvent>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.held.store(false, Ordering::Relaxed);
        self.automatic.store(false, Ordering::Relaxed);
        self.diagnostic.store(false, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        self.stopping.store(true, Ordering::Relaxed);
        // The callback owns the ring's producer, so the stream stops first and
        // the worker then drains what is left before it is joined.
        drop(self.stream.take());
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::warn!("the microphone worker panicked");
        }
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
        let signals = Signals {
            held: Arc::new(AtomicBool::new(false)),
            automatic: Arc::new(AtomicBool::new(false)),
            diagnostic: Arc::new(AtomicBool::new(false)),
            muted: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            far,
            events,
        };
        let stopping: Signal = Arc::new(AtomicBool::new(false));
        let wire = Wire::new(
            signals.clone(),
            VoiceGate::new(false)?,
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
        let _closed = reporter.send(VoiceEvent::Ready);
        Ok(Self {
            stream: Some(stream),
            worker: Some(worker),
            held: signals.held,
            automatic: signals.automatic,
            diagnostic: signals.diagnostic,
            muted: signals.muted,
            cancelled: signals.cancelled,
            stopping,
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

/// The processing the worker runs over everything the callback queued.
struct Wire {
    signals: Signals,
    gate: VoiceGate,
    filter: Option<StreamingResampler>,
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
        let filter = (rate != WIRE_RATE)
            .then(|| StreamingResampler::new(rate, WIRE_RATE))
            .transpose()?;
        Ok(Self {
            signals,
            gate,
            filter,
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
            level = self.listen(buffer, hold, automatic, &mut segments);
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

    /// Converts one block and feeds the gate; returns the meter level.
    fn listen(
        &mut self,
        buffer: &[f32],
        hold: bool,
        automatic: bool,
        segments: &mut Vec<Segment>,
    ) -> u32 {
        let mono = mixdown(buffer, self.channels);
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
            far: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            events,
        };
        let mut wire = Wire::new(
            signals,
            VoiceGate::new(false).unwrap(),
            2,
            WIRE_RATE,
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
}
