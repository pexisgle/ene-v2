//! Speaker playback: wire-rate resampling, the output stream and lip sync.

use super::Amplitude;
use super::pcm::{StreamingResampler, WIRE_RATE, decode};
use crate::renderer::Renderer;
use anyhow::{Context, Result};
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::AudioOutput;
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

/// Amplitude steps smaller than this are invisible on the avatar.
const LIP_STEP: f32 = 0.015;
/// How often the lip driver samples the mixer while audio is playing.
const LIP_PERIOD: Duration = Duration::from_millis(16);
/// Artificially loud samples used to map RMS onto the 0..1 lip range.
const LIP_GAIN: f32 = 5.0;
/// Longest audio kept queued, so a stalled device cannot grow without bound.
const MAX_QUEUED_SECONDS: usize = 300;

/// What the output stream and the lip driver agree on.
struct Live {
    companion: Mutex<String>,
    active: AtomicBool,
    wake: Notify,
}

impl Live {
    fn new() -> Self {
        Self {
            companion: Mutex::new(String::new()),
            active: AtomicBool::new(false),
            wake: Notify::new(),
        }
    }

    fn set_companion(&self, companion: &str) {
        self.companion.lock().clone_from(&companion.to_owned());
    }

    fn companion(&self) -> String {
        self.companion.lock().clone()
    }

    fn stop(&self) {
        self.active.store(false, Ordering::Release);
        self.wake.notify_one();
    }
}

/// Emits a lip amplitude only when it visibly changed.
#[derive(Default)]
struct LipGate {
    last: f32,
    sent: bool,
}

impl LipGate {
    fn next(&mut self, rms: f32) -> Option<f32> {
        if self.sent && (rms - self.last).abs() < LIP_STEP {
            return None;
        }
        self.sent = true;
        self.last = rms;
        Some(rms)
    }

    fn reset(&mut self) {
        self.sent = false;
        self.last = 0.;
    }
}

/// The queued audio the output callback drains.
#[derive(Default)]
struct Deck {
    samples: VecDeque<f32>,
    ended: bool,
}

pub(crate) struct Playback {
    stream: Option<cpal::Stream>,
    player: Arc<Mutex<Deck>>,
    amplitude: Amplitude,
    live: Arc<Live>,
    filter: Option<StreamingResampler>,
    rate: u32,
    pub companion: String,
    pub utterance: String,
    interrupted: String,
    _lip: Option<tokio::task::JoinHandle<()>>,
}

impl Playback {
    pub(crate) fn new() -> Self {
        Self {
            stream: None,
            player: Arc::new(Mutex::new(Deck::default())),
            amplitude: Arc::new(AtomicU32::new(0)),
            live: Arc::new(Live::new()),
            filter: None,
            rate: WIRE_RATE,
            companion: String::new(),
            utterance: String::new(),
            interrupted: String::new(),
            _lip: None,
        }
    }

    pub(crate) fn push(&mut self, packet: &AudioOutput) -> Result<()> {
        if packet.stop {
            if packet.companion_id.is_empty() || packet.companion_id == self.companion {
                self.clear();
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
        self.ensure_stream()?;
        let decoded = decode(&packet.pcm);
        let samples = match self.filter.as_mut() {
            Some(filter) => filter.push(&decoded)?,
            None => decoded,
        };
        let mut deck = self.player.lock();
        if deck.samples.len() > self.rate as usize * MAX_QUEUED_SECONDS {
            deck.samples.clear();
        }
        deck.samples.extend(samples);
        if packet.end {
            let tail = match self.filter.as_mut() {
                Some(filter) => filter.finish()?,
                None => Vec::new(),
            };
            deck.samples.extend(tail);
            deck.ended = true;
        }
        drop(deck);
        self.live.active.store(true, Ordering::Release);
        self.live.wake.notify_one();
        Ok(())
    }

    fn begin(&mut self, companion: &str, utterance: &str) {
        self.companion = companion.to_owned();
        self.utterance = utterance.to_owned();
        self.live.set_companion(companion);
    }

    fn ensure_stream(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }
        let device = cpal::default_host()
            .default_output_device()
            .context("no audio output device")?;
        let format = device.default_output_config()?;
        let config = format.config();
        self.rate = config.sample_rate;
        self.filter = (self.rate != WIRE_RATE)
            .then(|| StreamingResampler::new(WIRE_RATE, self.rate))
            .transpose()?;
        let player = self.player.clone();
        let amplitude = self.amplitude.clone();
        let live = self.live.clone();
        let stream = match format.sample_format() {
            SampleFormat::F32 => output::<f32>(&device, &config, player, amplitude, live),
            SampleFormat::I16 => output::<i16>(&device, &config, player, amplitude, live),
            SampleFormat::U16 => output::<u16>(&device, &config, player, amplitude, live),
            _ => anyhow::bail!("the audio output format is unsupported"),
        }?;
        stream.play()?;
        self.stream = Some(stream);
        Ok(())
    }

    pub(crate) fn interrupt(&mut self) {
        if !self.utterance.is_empty() {
            self.interrupted.clone_from(&self.utterance);
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        {
            let mut deck = self.player.lock();
            deck.samples.clear();
            deck.ended = false;
        }
        if let Some(filter) = self.filter.as_mut() {
            filter.reset();
        }
        self.utterance.clear();
        self.companion.clear();
        self.live.set_companion("");
        self.live.stop();
        self.amplitude.store(0, Ordering::Relaxed);
    }

    pub(crate) fn amplitude(&self) -> Amplitude {
        self.amplitude.clone()
    }

    /// Starts the lip driver on the runtime; it sleeps until audio is playing.
    pub(crate) fn attach_lip(&mut self, renderer: Renderer, handle: &tokio::runtime::Handle) {
        if self._lip.is_some() {
            return;
        }
        let live = self.live.clone();
        let amplitude = self.amplitude.clone();
        self._lip = Some(handle.spawn(async move {
            let mut gate = LipGate::default();
            let mut last_companion = String::new();
            loop {
                live.wake.notified().await;
                while live.active.load(Ordering::Acquire) {
                    tokio::time::sleep(LIP_PERIOD).await;
                    let companion = live.companion();
                    if companion.is_empty() {
                        continue;
                    }
                    let Some(value) = gate.next(f32::from_bits(amplitude.load(Ordering::Relaxed)))
                    else {
                        last_companion = companion;
                        continue;
                    };
                    last_companion = companion.clone();
                    renderer.lip(companion, value);
                }
                if !last_companion.is_empty() && gate.sent && gate.last != 0.0 {
                    renderer.lip(std::mem::take(&mut last_companion), 0.0);
                } else {
                    last_companion.clear();
                }
                gate.reset();
            }
        }));
    }
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    player: Arc<Mutex<Deck>>,
    amplitude: Amplitude,
    live: Arc<Live>,
) -> Result<cpal::Stream, cpal::Error> {
    let channels = usize::from(config.channels).max(1);
    device.build_output_stream(
        *config,
        move |buffer: &mut [T], _| {
            let mut energy = 0.0;
            let count = buffer.len() / channels;
            let mut deck = player.lock();
            for frame in buffer.chunks_mut(channels) {
                let sample = deck.samples.pop_front().unwrap_or(0.0);
                energy += sample * sample;
                frame.fill(sample.to_sample::<T>());
            }
            if deck.samples.is_empty() && deck.ended {
                deck.ended = false;
                live.active.store(false, Ordering::Release);
            }
            drop(deck);
            amplitude.store(
                ((energy / count.max(1) as f32).sqrt() * LIP_GAIN)
                    .min(1.0)
                    .to_bits(),
                Ordering::Relaxed,
            );
        },
        |_| {},
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One 16 ms tick of the lip driver: it only reads while audio is playing.
    fn tick(playback: &Playback, gate: &mut LipGate) -> Option<f32> {
        if !playback.live.active.load(Ordering::Acquire) {
            return None;
        }
        gate.next(f32::from_bits(playback.amplitude.load(Ordering::Relaxed)))
    }

    fn amplitude(playback: &Playback) -> f32 {
        f32::from_bits(playback.amplitude.load(Ordering::Relaxed))
    }

    #[test]
    fn clearing_playback_drops_the_companion_and_the_utterance() {
        let mut playback = Playback::new();
        playback.begin("companion-a", "utterance-1");
        playback.live.active.store(true, Ordering::Release);
        playback
            .amplitude
            .store(0.4f32.to_bits(), Ordering::Relaxed);
        assert_eq!(playback.companion, "companion-a");
        assert_eq!(playback.live.companion(), "companion-a");

        playback.clear();

        assert_eq!(playback.companion, "");
        assert_eq!(playback.utterance, "");
        assert_eq!(playback.live.companion(), "");
        assert!(!playback.live.active.load(Ordering::Acquire));
        assert_eq!(amplitude(&playback), 0.0);
    }

    /// The defect this guards: an unconditional 60 Hz loop shipped the same
    /// amplitude to the renderer as JSON on every frame while nothing changed.
    #[test]
    fn an_active_mixer_emits_lip_sync_only_when_the_amplitude_moves() {
        let mut playback = Playback::new();
        playback.begin("companion-a", "utterance-1");
        playback.live.active.store(true, Ordering::Release);
        playback
            .amplitude
            .store(0.5f32.to_bits(), Ordering::Relaxed);
        let mut gate = LipGate::default();

        assert_eq!(
            tick(&playback, &mut gate),
            Some(0.5),
            "the first value ships"
        );
        for frame in 0..30 {
            assert_eq!(
                tick(&playback, &mut gate),
                None,
                "an unchanged amplitude must stay silent on frame {frame}"
            );
        }
        playback
            .amplitude
            .store(0.9f32.to_bits(), Ordering::Relaxed);
        assert_eq!(tick(&playback, &mut gate), Some(0.9));
    }

    #[test]
    fn clearing_playback_stops_the_lip_stream_with_one_final_zero() {
        let mut playback = Playback::new();
        playback.begin("companion-a", "utterance-1");
        playback.live.active.store(true, Ordering::Release);
        playback
            .amplitude
            .store(0.5f32.to_bits(), Ordering::Relaxed);
        let mut gate = LipGate::default();
        assert_eq!(tick(&playback, &mut gate), Some(0.5));

        playback.clear();

        // The driver leaves its loop, emits the single closing zero, then idles.
        assert_eq!(tick(&playback, &mut gate), None, "the mixer stopped");
        assert_eq!(gate.next(amplitude(&playback)), Some(0.0));
        assert_eq!(gate.next(amplitude(&playback)), None, "no further output");
    }

    #[test]
    fn the_lip_gate_ignores_amplitudes_below_the_threshold() {
        let mut gate = LipGate::default();
        assert_eq!(gate.next(0.5), Some(0.5));
        assert_eq!(gate.next(0.5), None);
        assert_eq!(gate.next(0.505), None, "below the 0.015 step");
        assert_eq!(gate.next(0.52), Some(0.52), "a visible move ships");
        assert_eq!(gate.next(0.0), Some(0.0));
        assert_eq!(gate.next(0.0), None);
        gate.reset();
        assert_eq!(gate.next(0.0), Some(0.0), "a reset re-arms the gate");
    }
}
