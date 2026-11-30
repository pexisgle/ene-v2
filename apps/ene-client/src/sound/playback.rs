//! Speaker playback: wire-rate resampling, the output stream and lip sync.

use super::Amplitude;
use super::pcm::StreamingResampler;
use anyhow::{Context, Result};
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_client_core::frame::AvatarFrameState;
use ene_rpc::AudioOutput;
use ene_rpc::pcm::{WIRE_RATE, decode};
use parking_lot::Mutex;
use std::{collections::VecDeque, sync::Arc};

/// Artificially loud samples used to map RMS onto the 0..1 lip range.
const LIP_GAIN: f32 = 5.0;
/// Longest audio kept queued, so a stalled device cannot grow without bound.
const MAX_QUEUED_SECONDS: usize = 300;

/// The queued audio the output callback drains.
#[derive(Default)]
struct Deck {
    samples: VecDeque<f32>,
    ended: bool,
}

pub(crate) struct Playback {
    stream: Option<cpal::Stream>,
    player: Arc<Mutex<Deck>>,
    frame: Arc<AvatarFrameState>,
    filter: Option<StreamingResampler>,
    rate: u32,
    pub companion: String,
    pub utterance: String,
    interrupted: String,
}

impl Playback {
    pub(crate) fn new(frame: Arc<AvatarFrameState>) -> Self {
        Self {
            stream: None,
            player: Arc::new(Mutex::new(Deck::default())),
            frame,
            filter: None,
            rate: WIRE_RATE,
            companion: String::new(),
            utterance: String::new(),
            interrupted: String::new(),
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
        self.frame.set_playing(true);
        Ok(())
    }

    fn begin(&mut self, companion: &str, utterance: &str) {
        self.companion = companion.to_owned();
        self.utterance = utterance.to_owned();
        self.frame.set_speaker(companion);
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
        let frame = self.frame.clone();
        let stream = match format.sample_format() {
            SampleFormat::F32 => output::<f32>(&device, &config, player, frame),
            SampleFormat::I16 => output::<i16>(&device, &config, player, frame),
            SampleFormat::U16 => output::<u16>(&device, &config, player, frame),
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
            self.frame.set_speaker("");
        }
        if let Some(filter) = self.filter.as_mut() {
            filter.reset();
        }
        self.utterance.clear();
        self.companion.clear();
    }

    pub(crate) fn amplitude(&self) -> Amplitude {
        self.frame.meter()
    }
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    player: Arc<Mutex<Deck>>,
    frame: Arc<AvatarFrameState>,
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
                frame.set_playing(false);
            }
            frame.set_amplitude((energy / count.max(1) as f32).sqrt() * LIP_GAIN);
        },
        |_| {},
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
