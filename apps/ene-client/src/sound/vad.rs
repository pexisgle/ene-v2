//! Voice-activity gating: `earshot` scoring, tone rejection and utterance framing.

use super::Segment;
use super::pcm::{StreamingResampler, VAD_RATE};
use anyhow::Result;
use ene_rpc::pcm::{WIRE_RATE, encode};
use std::collections::VecDeque;

/// One detector frame: 16 ms of 24 kHz audio, converted to 256 samples of 16 kHz.
const FRAME_SAMPLES: usize = WIRE_RATE as usize * 16 / 1_000;
/// The sample count `earshot` requires.
const VAD_FRAME_SAMPLES: usize = VAD_RATE as usize * 16 / 1_000;
/// Frames above the start threshold before a segment opens.
const START_FRAMES: u16 = 3;
/// 608 ms of grace after speech stops before the segment closes.
const HANGOVER_FRAMES: u16 = 38;
/// About 15 s: a long monologue is committed in pieces.
const MAX_ACTIVE_FRAMES: u16 = 937;
/// 560 ms of audio kept before the trigger so the first word is not clipped.
const PRE_ROLL_SAMPLES: usize = FRAME_SAMPLES * 35;
/// The audio sent per chunk while an utterance is open.
const CHUNK_SAMPLES: usize = WIRE_RATE as usize / 10;
const START_SCORE: f32 = 0.55;
const CONTINUE_SCORE: f32 = 0.35;

/// Rejects a steady tone by comparing it against its own neighbour samples.
///
/// A pure sine has a single dominant autocorrelation peak, so the centre and
/// neighbour differences are collinear. Speech and noise have broadband
/// structure that breaks the collinearity.
pub(crate) fn is_single_tone(frame: &[f32]) -> bool {
    let (mut center_power, mut neighbor_power, mut product) = (0., 0., 0.);
    for samples in frame.windows(13) {
        let before = f64::from(samples[4] - samples[0]);
        let center = f64::from(samples[8] - samples[4]);
        let after = f64::from(samples[12] - samples[8]);
        let neighbors = (before + after) * 0.5;
        center_power += center * center;
        neighbor_power += neighbors * neighbors;
        product += center * neighbors;
    }
    center_power * neighbor_power - product * product <= 0.0001 * center_power * center_power
}

/// Frames the microphone signal into utterances.
pub(crate) struct VoiceGate {
    detector: Box<earshot::Detector>,
    filter: StreamingResampler,
    active: bool,
    forced: bool,
    diagnostic: bool,
    speech_frames: u16,
    hangover: u16,
    active_frames: u16,
    pending: Vec<f32>,
    vad: Vec<f32>,
    pre_roll: VecDeque<f32>,
    audio: Vec<f32>,
}

impl VoiceGate {
    pub(crate) fn new(diagnostic: bool) -> Result<Self> {
        Ok(Self {
            detector: earshot::Detector::default_boxed(),
            filter: StreamingResampler::with_chunk(WIRE_RATE, VAD_RATE, FRAME_SAMPLES)?,
            active: false,
            forced: false,
            diagnostic,
            speech_frames: 0,
            hangover: 0,
            active_frames: 0,
            pending: Vec::new(),
            vad: Vec::new(),
            pre_roll: VecDeque::with_capacity(PRE_ROLL_SAMPLES),
            audio: Vec::with_capacity(CHUNK_SAMPLES * 2),
        })
    }

    pub(crate) fn active(&self) -> bool {
        self.active
    }

    pub(crate) fn set_diagnostic(&mut self, diagnostic: bool) {
        if !self.active {
            self.diagnostic = diagnostic;
        }
    }

    /// Feeds one audio buffer. `hold` bypasses the detector (push to talk) and
    /// `auto` enables it; neither means the microphone is idle.
    pub(crate) fn push(
        &mut self,
        samples: &[f32],
        hold: bool,
        auto: bool,
        out: &mut Vec<Segment>,
    ) -> Result<()> {
        if hold {
            if !self.active {
                self.begin(out);
            }
            self.forced = true;
            self.audio.extend_from_slice(samples);
            self.flush_chunks(out);
            return Ok(());
        }
        if self.forced {
            self.forced = false;
            self.finish(out);
            self.pending.clear();
            return Ok(());
        }
        if !auto {
            self.discard();
            return Ok(());
        }
        self.frames(samples, out)
    }

    /// Drops any utterance without committing it.
    pub(crate) fn discard(&mut self) {
        self.active = false;
        self.forced = false;
        self.speech_frames = 0;
        self.hangover = 0;
        self.active_frames = 0;
        self.pending.clear();
        self.vad.clear();
        self.pre_roll.clear();
        self.audio.clear();
        self.detector.reset();
        self.filter.reset();
    }

    fn frames(&mut self, samples: &[f32], out: &mut Vec<Segment>) -> Result<()> {
        self.pending.extend_from_slice(samples);
        let mut offset = 0;
        while let Some(frame) = self.pending[offset..]
            .first_chunk::<FRAME_SAMPLES>()
            .copied()
        {
            offset += FRAME_SAMPLES;
            self.vad.extend(self.filter.push(&frame)?);
            while let Some(window) = self.vad.first_chunk::<VAD_FRAME_SAMPLES>().copied() {
                self.vad.drain(..VAD_FRAME_SAMPLES);
                let score = self.score(window);
                self.frame(&frame, score, out);
            }
        }
        self.pending.drain(..offset);
        Ok(())
    }

    fn score(&mut self, mut window: [f32; VAD_FRAME_SAMPLES]) -> f32 {
        for sample in &mut window {
            *sample = if sample.is_finite() {
                sample.clamp(-1., 1.)
            } else {
                0.
            };
        }
        if is_single_tone(&window) {
            return 0.;
        }
        self.detector.predict_f32(&window)
    }

    fn frame(&mut self, frame: &[f32], score: f32, out: &mut Vec<Segment>) {
        if !self.active {
            self.push_pre_roll(frame);
            if score >= START_SCORE {
                self.speech_frames += 1;
            } else {
                self.speech_frames = 0;
            }
            if self.speech_frames >= START_FRAMES {
                self.begin(out);
                self.audio.extend(self.pre_roll.drain(..));
                self.flush_chunks(out);
                self.active_frames = 1;
            }
            return;
        }
        if score >= CONTINUE_SCORE {
            self.hangover = HANGOVER_FRAMES;
        } else if self.hangover == 0 {
            self.finish(out);
            self.push_pre_roll(frame);
            return;
        } else {
            self.hangover -= 1;
        }
        self.audio.extend_from_slice(frame);
        self.flush_chunks(out);
        self.active_frames = self.active_frames.saturating_add(1);
        if self.active_frames >= MAX_ACTIVE_FRAMES {
            self.finish(out);
        }
    }

    fn push_pre_roll(&mut self, frame: &[f32]) {
        let excess = (self.pre_roll.len() + frame.len()).saturating_sub(PRE_ROLL_SAMPLES);
        self.pre_roll.drain(..excess);
        self.pre_roll.extend(frame);
    }

    fn begin(&mut self, out: &mut Vec<Segment>) {
        self.active = true;
        self.speech_frames = 0;
        self.hangover = HANGOVER_FRAMES;
        self.active_frames = 0;
        self.audio.clear();
        out.push(Segment::Start {
            diagnostic: self.diagnostic,
        });
    }

    fn flush_chunks(&mut self, out: &mut Vec<Segment>) {
        while self.audio.len() >= CHUNK_SAMPLES {
            let pcm = encode(&self.audio[..CHUNK_SAMPLES]);
            self.audio.drain(..CHUNK_SAMPLES);
            out.push(Segment::Chunk {
                pcm,
                rate: WIRE_RATE,
                diagnostic: self.diagnostic,
            });
        }
    }

    fn finish(&mut self, out: &mut Vec<Segment>) {
        if !self.active {
            self.discard();
            return;
        }
        self.flush_chunks(out);
        if !self.audio.is_empty() {
            let pcm = encode(&self.audio);
            self.audio.clear();
            out.push(Segment::Chunk {
                pcm,
                rate: WIRE_RATE,
                diagnostic: self.diagnostic,
            });
        }
        let diagnostic = self.diagnostic;
        self.discard();
        out.push(Segment::Commit { diagnostic });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let phase = std::f64::consts::TAU * 220.0 * index as f64 / f64::from(rate);
                (phase.sin() * 0.6) as f32
            })
            .collect()
    }

    /// A voiced vowel: a harmonic stack shaped by a 4 Hz syllable envelope.
    fn envelope(rate: u32, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let time = index as f64 / f64::from(rate);
                let syllable = (std::f64::consts::TAU * 4.0 * time).sin().abs();
                let glide = 1.0 + 0.15 * (std::f64::consts::TAU * 1.3 * time).sin();
                let mut value = 0.;
                for (harmonic, weight) in [(1.0, 0.5), (2.0, 0.3), (3.0, 0.2), (5.0, 0.1)] {
                    value +=
                        weight * (std::f64::consts::TAU * 140.0 * harmonic * glide * time).sin();
                }
                (value * syllable * 0.5) as f32
            })
            .collect()
    }

    /// Converts a signal and cuts one whole detector frame out of its middle, so
    /// the comparison sees noise and speech exactly as `earshot` would.
    fn window(rate: u32, signal: &[f32]) -> [f32; VAD_FRAME_SAMPLES] {
        let mut filter = StreamingResampler::new(rate, VAD_RATE).unwrap();
        let mut converted = filter.push(signal).unwrap();
        converted.extend(filter.finish().unwrap());
        let middle = converted.len() / 2;
        let start = middle.saturating_sub(VAD_FRAME_SAMPLES / 2);
        let mut frame = [0.; VAD_FRAME_SAMPLES];
        let take = converted.len().saturating_sub(start).min(VAD_FRAME_SAMPLES);
        frame[..take].copy_from_slice(&converted[start..start + take]);
        frame
    }

    #[test]
    fn a_pure_sine_is_rejected_as_a_single_tone() {
        let tone = sine(WIRE_RATE, FRAME_SAMPLES * 40);
        assert!(is_single_tone(&window(WIRE_RATE, &tone)));
        let mut gate = VoiceGate::new(false).unwrap();
        let mut out = Vec::new();
        for frame in tone.chunks(FRAME_SAMPLES) {
            gate.push(frame, false, true, &mut out).unwrap();
        }
        assert!(
            !out.iter()
                .any(|segment| matches!(segment, Segment::Start { .. })),
            "a steady tone must never open an utterance"
        );
        assert!(!gate.active());
    }

    #[test]
    fn a_speech_like_envelope_is_accepted() {
        let speech = envelope(WIRE_RATE, FRAME_SAMPLES * 40);
        assert!(
            !is_single_tone(&window(WIRE_RATE, &speech)),
            "a harmonic stack must not be mistaken for a tone"
        );
        let mut gate = VoiceGate::new(false).unwrap();
        let mut out = Vec::new();
        for frame in speech.chunks(FRAME_SAMPLES) {
            gate.push(frame, false, true, &mut out).unwrap();
        }
        assert!(
            out.iter()
                .any(|segment| matches!(segment, Segment::Start { .. })),
            "speech-like audio must open an utterance"
        );
    }

    #[test]
    fn a_held_utterance_streams_a_chunk_every_hundred_milliseconds() {
        let mut gate = VoiceGate::new(false).unwrap();
        let mut out = Vec::new();
        for _ in 0..25 {
            gate.push(&vec![0.1; FRAME_SAMPLES], true, false, &mut out)
                .unwrap();
        }
        assert!(matches!(out.first(), Some(Segment::Start { .. })));
        let chunks = out
            .iter()
            .filter(|segment| matches!(segment, Segment::Chunk { .. }))
            .count();
        assert_eq!(chunks, 4, "25 frames are 400 ms, one chunk per 100 ms");
        assert!(
            out.iter().all(|segment| {
                !matches!(segment, Segment::Chunk { pcm, .. } if pcm.len() > CHUNK_SAMPLES * 2)
            }),
            "a chunk carries one hundred milliseconds of 16-bit PCM"
        );

        out.clear();
        gate.push(&[0.; FRAME_SAMPLES], false, false, &mut out)
            .unwrap();
        assert!(matches!(out.last(), Some(Segment::Commit { .. })));
        assert!(!gate.active());
    }
}
