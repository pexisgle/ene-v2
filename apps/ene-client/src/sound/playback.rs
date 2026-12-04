//! Speaker playback: wire-rate resampling, the output stream and lip sync.

use super::{Amplitude, LIP_GAIN};
use crate::overlay::core::frame::AvatarFrameState;
use anyhow::{Context, Result};
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::AudioOutput;
use ene_rpc::pcm::{StreamingResampler, WIRE_RATE, decode};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// Longest audio the ring keeps queued, so a stalled device cannot grow without
/// bound. It is allocated once, per output stream.
const MAX_QUEUED_SECONDS: usize = 30;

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
}

pub(crate) struct Playback {
    stream: Option<cpal::Stream>,
    producer: Option<Producer<f32>>,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
    filter: Option<StreamingResampler>,
    /// Samples handed to the ring, so a flush can name how many to discard.
    queued: u64,
    /// Set once per overflow so a stall logs a single warning.
    starved: bool,
    pub companion: String,
    pub utterance: String,
    interrupted: String,
}

impl Playback {
    pub(crate) fn new(frame: Arc<AvatarFrameState>) -> Self {
        Self {
            stream: None,
            producer: None,
            shared: Arc::new(Shared::default()),
            frame,
            filter: None,
            queued: 0,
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

    /// Opens the output stream, replacing one the device reported as failed.
    fn ensure_stream(&mut self) -> Result<()> {
        if self.shared.failed.swap(false, Ordering::Relaxed) {
            tracing::warn!("reopening the audio output after a device error");
            self.shutdown();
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
        self.starved = false;
        let (producer, consumer) = RingBuffer::new(rate as usize * MAX_QUEUED_SECONDS);
        let stream = build(
            &device,
            &config,
            format.sample_format(),
            consumer,
            Arc::clone(&self.shared),
            Arc::clone(&self.frame),
        )?;
        stream.play()?;
        self.filter = filter;
        self.producer = Some(producer);
        self.stream = Some(stream);
        Ok(())
    }

    /// Drops the stream so its callback releases the ring, and forgets the queue.
    fn shutdown(&mut self) {
        drop(self.stream.take());
        drop(self.producer.take());
        self.shared.flush.store(false, Ordering::Relaxed);
        self.shared.ended.store(false, Ordering::Relaxed);
        self.queued = 0;
        self.starved = false;
    }

    /// Lets go of an utterance whose audio has fully played, reporting whether
    /// it did so the caller can redraw.
    pub(crate) fn settle(&mut self) -> bool {
        if self.utterance.is_empty() || !self.shared.drained.swap(false, Ordering::Acquire) {
            return false;
        }
        self.utterance.clear();
        self.companion.clear();
        self.frame.set_speaker("");
        true
    }

    pub(crate) fn interrupt(&mut self) {
        if !self.utterance.is_empty() {
            self.interrupted.clone_from(&self.utterance);
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.discard_queued();
        self.frame.set_speaker("");
        if let Some(filter) = self.filter.as_mut() {
            filter.reset();
        }
        self.utterance.clear();
        self.companion.clear();
    }

    /// Asks the callback to drop what it has queued but not played yet.
    fn discard_queued(&mut self) {
        self.shared.target.store(self.queued, Ordering::Relaxed);
        self.shared.flush.store(true, Ordering::Release);
        self.shared.ended.store(false, Ordering::Relaxed);
        self.starved = false;
    }

    pub(crate) fn amplitude(&self) -> Amplitude {
        self.frame.meter()
    }
}

/// Starts a stream whose callback only moves samples out of the ring.
fn build(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    consumer: Consumer<f32>,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => output::<f32>(device, config, consumer, shared, frame),
        SampleFormat::I16 => output::<i16>(device, config, consumer, shared, frame),
        SampleFormat::I32 => output::<i32>(device, config, consumer, shared, frame),
        SampleFormat::F64 => output::<f64>(device, config, consumer, shared, frame),
        SampleFormat::U16 => output::<u16>(device, config, consumer, shared, frame),
        _ => anyhow::bail!("the audio output format is unsupported"),
    }
    .map_err(anyhow::Error::from)
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut consumer: Consumer<f32>,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
) -> Result<cpal::Stream, cpal::Error> {
    let channels = usize::from(config.channels).max(1);
    let failure = Arc::clone(&shared);
    let mut played = 0_u64;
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
            for slot in buffer.chunks_mut(channels) {
                let sample = match consumer.pop() {
                    Ok(sample) => {
                        played += 1;
                        sample
                    }
                    Err(_) => 0.0,
                };
                energy += sample * sample;
                slot.fill(sample.to_sample::<T>());
            }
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
        let mut playback = Playback::new(Arc::new(AvatarFrameState::default()));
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
        let mut playback = Playback::new(frame.clone());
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
        let mut playback = Playback::new(Arc::new(AvatarFrameState::default()));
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
        let mut playback = Playback::new(frame);
        playback.queued = 4_800;
        playback.clear();
        assert_eq!(playback.shared.target.load(Ordering::Relaxed), 4_800);
        assert!(playback.shared.flush.load(Ordering::Relaxed));
    }
}
