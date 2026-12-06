//! Voice-activity gating: `earshot` scoring, tone rejection and utterance framing.

use super::Segment;
use ene_rpc::pcm::{VOICE_RATE, encode};
use std::collections::VecDeque;

/// One detector frame: 16 ms of 16 kHz audio, which is 256 samples.
pub(crate) const VAD_FRAME_SAMPLES: usize = VOICE_RATE as usize * 16 / 1_000;
/// The audio sent per chunk while an utterance is open: 640 samples, which is
/// 40 ms at 16 kHz.
pub(crate) const CHUNK_SAMPLES: usize = VOICE_RATE as usize / 25;
/// The pre-roll kept before the trigger, so the first word is not clipped:
/// 14 frames, which is 224 ms.
const PRE_ROLL_FRAMES: usize = 14;
/// `earshot`'s score memory, the smoothing its own segmenter applies.
const SMOOTHING: f32 = 0.4;
/// A monologue commits at the first pause after 25 s instead of at 30 s.
const SOFT_MAX_FRAMES: u16 = 1562;
const SOFT_PAUSE_FRAMES: u16 = 13;
/// A monologue commits unconditionally after 30 s.
const HARD_MAX_FRAMES: u16 = 1875;
/// Far-end level above which an envelope counts as playback.
const FAR_FLOOR: f32 = 0.008;
/// The near-end level that can interrupt the speaker on its own.
const BARGE_MIN_RMS: f32 = 0.032;
/// How much louder than the echo the near end must be to interrupt.
const BARGE_RATIO: f32 = 1.5;
/// Frames a barge-in onset needs beyond a quiet-room onset.
const BARGE_ONSET_EXTRA: u16 = 2;
/// The level the bounded near-end gain aims for, so quiet speech still scores.
const VAD_GAIN_TARGET: f32 = 0.20;
/// The gain envelope's floor, and the value it resets to.
const PEAK_FLOOR: f32 = 0.03;
const PEAK_ATTACK: f32 = 0.08;
const PEAK_RELEASE: f32 = 0.0005;

/// One detector frame of 16 kHz audio.
type Frame = [f32; VAD_FRAME_SAMPLES];

/// One block of microphone audio and the flags that judge it.
#[derive(Clone, Copy)]
pub(crate) struct Block<'a> {
    pub samples: &'a [f32],
    /// Push to talk: record the input without the detector.
    pub hold: bool,
    /// Automatic detection is armed.
    pub automatic: bool,
    /// The decaying far-end echo envelope of the speaker output.
    pub far: f32,
    /// The recognizer already knows where the turn ends.
    pub early_commit: bool,
}

/// How eagerly the detector opens an utterance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VadSensitivity {
    Low,
    #[default]
    Normal,
    High,
}

/// How long a pause keeps an utterance open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VadPause {
    Short,
    #[default]
    Normal,
    Long,
}

/// The packed bit that carries [`VadPreset::speculative`].
const SPECULATIVE_BIT: u8 = 1 << 4;

/// Keeps a settings file written before the early hint existed on its
/// low-latency default.
const fn default_true() -> bool {
    true
}

/// The persisted detection preset, packed into one atomic byte for the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct VadPreset {
    pub(crate) sensitivity: VadSensitivity,
    pub(crate) pause: VadPause,
    /// Whether a pause starts recognition before the utterance is committed.
    #[serde(default = "default_true")]
    pub(crate) speculative: bool,
}

impl Default for VadPreset {
    fn default() -> Self {
        Self {
            sensitivity: VadSensitivity::default(),
            pause: VadPause::default(),
            speculative: default_true(),
        }
    }
}

impl VadPreset {
    pub(crate) fn encode(self) -> u8 {
        let sensitivity = match self.sensitivity {
            VadSensitivity::Low => 0,
            VadSensitivity::Normal => 1,
            VadSensitivity::High => 2,
        };
        let pause = match self.pause {
            VadPause::Short => 0,
            VadPause::Normal => 1,
            VadPause::Long => 2,
        };
        let speculative = if self.speculative { SPECULATIVE_BIT } else { 0 };
        sensitivity | (pause << 2) | speculative
    }

    /// Reads a packed preset, mapping anything unknown back to the default.
    pub(crate) fn decode(bits: u8) -> Self {
        let sensitivity = match bits & 0b11 {
            0 => VadSensitivity::Low,
            2 => VadSensitivity::High,
            _ => VadSensitivity::Normal,
        };
        let pause = match (bits >> 2) & 0b11 {
            0 => VadPause::Short,
            2 => VadPause::Long,
            _ => VadPause::Normal,
        };
        Self {
            sensitivity,
            pause,
            speculative: bits & SPECULATIVE_BIT != 0,
        }
    }
}

/// The thresholds one frame is judged against.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VadConfig {
    pub(crate) start_score: f32,
    pub(crate) continue_score: f32,
    pub(crate) barge_start_score: f32,
    pub(crate) onset_voiced_frames: u16,
    pub(crate) onset_window_frames: u16,
    pub(crate) min_utterance_voiced_frames: u16,
    pub(crate) min_rms: f32,
    pub(crate) max_vad_gain: f32,
    pub(crate) hangover_frames: u16,
    pub(crate) post_roll_frames: u16,
    /// The silence that starts recognition before the utterance is committed.
    pub(crate) speculative_pause_frames: u16,
    pub(crate) speculative: bool,
    pub(crate) smoothing: f32,
    pub(crate) pre_roll_frames: usize,
    pub(crate) soft_max_frames: u16,
    pub(crate) soft_pause_frames: u16,
    pub(crate) hard_max_frames: u16,
    pub(crate) far_floor: f32,
    pub(crate) barge_min_rms: f32,
    pub(crate) barge_ratio: f32,
    pub(crate) barge_onset_extra: u16,
}

impl VadConfig {
    pub(crate) fn from_preset(preset: VadPreset) -> Self {
        let base = Self::default();
        let sensitivity = match preset.sensitivity {
            VadSensitivity::Low => Self {
                start_score: 0.65,
                continue_score: 0.42,
                barge_start_score: 0.78,
                onset_voiced_frames: 7,
                onset_window_frames: 10,
                min_utterance_voiced_frames: 12,
                min_rms: 0.0025,
                max_vad_gain: 2.5,
                ..base
            },
            VadSensitivity::Normal => base,
            VadSensitivity::High => Self {
                start_score: 0.40,
                continue_score: 0.26,
                barge_start_score: 0.58,
                onset_voiced_frames: 4,
                onset_window_frames: 8,
                min_utterance_voiced_frames: 7,
                min_rms: 0.0005,
                max_vad_gain: 6.0,
                ..base
            },
        };
        let (hangover_frames, post_roll_frames) = match preset.pause {
            VadPause::Short => (28, 7),
            VadPause::Normal => (40, 7),
            VadPause::Long => (62, 10),
        };
        Self {
            hangover_frames,
            post_roll_frames,
            speculative: preset.speculative,
            ..sensitivity
        }
    }
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            start_score: 0.52,
            continue_score: 0.34,
            barge_start_score: 0.68,
            onset_voiced_frames: 5,
            onset_window_frames: 9,
            min_utterance_voiced_frames: 9,
            min_rms: 0.0012,
            max_vad_gain: 4.0,
            hangover_frames: 40,
            post_roll_frames: 7,
            speculative_pause_frames: 14,
            speculative: default_true(),
            smoothing: SMOOTHING,
            pre_roll_frames: PRE_ROLL_FRAMES,
            soft_max_frames: SOFT_MAX_FRAMES,
            soft_pause_frames: SOFT_PAUSE_FRAMES,
            hard_max_frames: HARD_MAX_FRAMES,
            far_floor: FAR_FLOOR,
            barge_min_rms: BARGE_MIN_RMS,
            barge_ratio: BARGE_RATIO,
            barge_onset_extra: BARGE_ONSET_EXTRA,
        }
    }
}

/// Rejects a steady tone by comparing it against its own neighbour samples.
///
/// A pure sine has a single dominant autocorrelation peak, so the centre and
/// neighbour differences are collinear. Speech and noise have broadband
/// structure that breaks the collinearity. Digital silence has no centre power
/// at all and is not a tone.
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
    if center_power <= 1e-12 {
        return false;
    }
    center_power * neighbor_power - product * product <= 0.0001 * center_power * center_power
}

/// Where one detector frame sits in the utterance state machine.
enum GateState {
    Idle,
    Pending {
        hits: VecDeque<bool>,
        buffered: Vec<Frame>,
        barge_in: bool,
    },
    Active {
        voiced_frames: u16,
        silence_frames: u16,
        active_frames: u16,
        tail: VecDeque<Frame>,
        /// Whether the post-roll was already sent with a [`Segment::Speculative`].
        speculative_sent: bool,
    },
    Forced,
}

/// The onset search carried between frames.
struct PendingOnset {
    hits: VecDeque<bool>,
    buffered: Vec<Frame>,
    barge_in: bool,
}

/// The bookkeeping an open utterance carries between frames.
struct ActiveUtterance {
    voiced: u16,
    silence: u16,
    active: u16,
    tail: VecDeque<Frame>,
    speculative_sent: bool,
}

/// One frame and the levels that judge it.
#[derive(Clone, Copy)]
struct Window {
    frame: Frame,
    rms: f32,
    far: f32,
}

/// Frames the microphone signal into utterances at the 16 kHz voice rate.
pub(crate) struct VoiceGate {
    detector: Box<earshot::Detector>,
    preset: VadPreset,
    config: VadConfig,
    state: GateState,
    diagnostic: bool,
    smoothed: f32,
    peak: f32,
    pending: VecDeque<f32>,
    pre_roll: VecDeque<Frame>,
    audio: Vec<f32>,
}

impl VoiceGate {
    pub(crate) fn with_preset(diagnostic: bool, preset: VadPreset) -> Self {
        Self {
            detector: earshot::Detector::default_boxed(),
            preset,
            config: VadConfig::from_preset(preset),
            state: GateState::Idle,
            diagnostic,
            smoothed: 0.0,
            peak: PEAK_FLOOR,
            pending: VecDeque::with_capacity(VAD_FRAME_SAMPLES * 4),
            pre_roll: VecDeque::with_capacity(PRE_ROLL_FRAMES),
            audio: Vec::with_capacity(CHUNK_SAMPLES * 2),
        }
    }

    pub(crate) fn active(&self) -> bool {
        matches!(self.state, GateState::Active { .. } | GateState::Forced)
    }

    /// Applies a new preset without touching the detector or the buffered audio,
    /// so a change from the settings window lands mid-utterance.
    pub(crate) fn set_preset(&mut self, preset: VadPreset) {
        if preset == self.preset {
            return;
        }
        self.preset = preset;
        self.config = VadConfig::from_preset(preset);
        let excess = self
            .pre_roll
            .len()
            .saturating_sub(self.config.pre_roll_frames);
        self.pre_roll.drain(..excess);
    }

    pub(crate) fn set_diagnostic(&mut self, diagnostic: bool) {
        if !self.active() {
            self.diagnostic = diagnostic;
        }
    }

    /// Feeds one block of the microphone signal.
    ///
    /// A block whose `hold` is set bypasses the detector (push to talk) and one
    /// that is not `automatic` means the microphone is idle; neither arms the
    /// detector. The `early_commit` hint ends the utterance at the next pause the
    /// speech recognizer already treats as the end of a turn.
    pub(crate) fn push(&mut self, block: Block<'_>, out: &mut Vec<Segment>) {
        if block.hold {
            self.hold(block.samples, out);
            return;
        }
        if matches!(self.state, GateState::Forced) {
            self.release(out);
            return;
        }
        if !block.automatic {
            self.discard();
            return;
        }
        self.frames(block.samples, block.far, block.early_commit, out);
    }

    /// Drops everything, including the detector's history; used when the
    /// microphone is muted, cancelled or auto detection is turned off.
    pub(crate) fn discard(&mut self) {
        self.state = GateState::Idle;
        self.pending.clear();
        self.pre_roll.clear();
        self.audio.clear();
        self.smoothed = 0.0;
        self.peak = PEAK_FLOOR;
        self.detector.reset();
    }

    /// Ends an utterance in place: the detector, the pre-roll and the samples
    /// that are not yet a whole frame all survive, so the next onset is judged
    /// on continuous audio.
    fn finish_utterance(&mut self) {
        self.state = GateState::Idle;
        self.audio.clear();
    }

    fn hold(&mut self, samples: &[f32], out: &mut Vec<Segment>) {
        if !self.active() {
            self.audio.clear();
            out.push(Segment::Start {
                diagnostic: self.diagnostic,
            });
        }
        self.state = GateState::Forced;
        self.audio.extend_from_slice(samples);
        self.flush_chunks(out);
    }

    fn release(&mut self, out: &mut Vec<Segment>) {
        self.flush_chunks(out);
        self.flush_remaining(out);
        self.finish_utterance();
        // The held buffer must not replay into the next automatic utterance.
        self.pending.clear();
        out.push(Segment::Commit {
            diagnostic: self.diagnostic,
        });
    }

    fn frames(&mut self, samples: &[f32], far: f32, early_commit: bool, out: &mut Vec<Segment>) {
        self.pending.extend(samples.iter().copied());
        let mut frame = [0.; VAD_FRAME_SAMPLES];
        while self.pending.len() >= VAD_FRAME_SAMPLES {
            for (slot, sample) in frame.iter_mut().zip(self.pending.iter()) {
                *slot = *sample;
            }
            self.pending.drain(..VAD_FRAME_SAMPLES);
            self.frame(frame, far, early_commit, out);
        }
    }

    fn frame(&mut self, frame: Frame, far: f32, early_commit: bool, out: &mut Vec<Segment>) {
        let (score, rms) = self.score(&frame);
        let memory = self.config.smoothing;
        self.smoothed = memory * self.smoothed + (1.0 - memory) * score;
        let window = Window { frame, rms, far };
        match std::mem::replace(&mut self.state, GateState::Idle) {
            GateState::Idle => self.idle_frame(window),
            GateState::Pending {
                hits,
                buffered,
                barge_in,
            } => {
                let onset = PendingOnset {
                    hits,
                    buffered,
                    barge_in,
                };
                self.pending_frame(window, onset, out);
            }
            GateState::Active {
                voiced_frames,
                silence_frames,
                active_frames,
                tail,
                speculative_sent,
            } => {
                let utterance = ActiveUtterance {
                    voiced: voiced_frames,
                    silence: silence_frames,
                    active: active_frames,
                    tail,
                    speculative_sent,
                };
                self.active_frame(window, utterance, early_commit, out);
            }
            GateState::Forced => self.hold(&window.frame, out),
        }
    }

    /// Scores one frame, returning the gated score and the raw RMS.
    ///
    /// The detector always sees every frame: its 3-frame FFT window and the
    /// `minGRU` state must keep moving, or the next utterance starts blind. The
    /// bounded gain only scales the copy handed to the detector, never the PCM
    /// buffered for speech recognition.
    fn score(&mut self, frame: &Frame) -> (f32, f32) {
        let rms = rms(frame);
        self.peak = if rms > self.peak {
            self.peak + PEAK_ATTACK * (rms - self.peak)
        } else {
            self.peak * (1.0 - PEAK_RELEASE)
        };
        self.peak = self.peak.clamp(PEAK_FLOOR, 1.0);
        let gain = (VAD_GAIN_TARGET / self.peak).clamp(1.0, self.config.max_vad_gain.max(1.0));
        let mut scaled = *frame;
        for sample in &mut scaled {
            *sample = if sample.is_finite() {
                (*sample * gain).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        let raw = self.detector.predict(scaled).as_f32();
        let rejected = rms < self.config.min_rms || is_single_tone(frame);
        (if rejected { 0.0 } else { raw }, rms)
    }

    fn idle_frame(&mut self, window: Window) {
        let far_active = window.far > self.config.far_floor;
        if !self.onset_match(window, far_active) {
            self.push_pre_roll(window.frame);
            return;
        }
        // The trigger frame belongs to the onset buffer, never to both buffers.
        self.state = GateState::Pending {
            hits: VecDeque::from([true]),
            buffered: vec![window.frame],
            barge_in: far_active,
        };
    }

    /// Whether one frame is strong enough to start, or to extend, an onset.
    fn onset_match(&self, window: Window, barge_in: bool) -> bool {
        if barge_in {
            self.smoothed >= self.config.barge_start_score
                && window.rms >= self.barge_bar(window.far)
        } else {
            self.smoothed >= self.config.start_score
        }
    }

    /// The near-end level that beats the echo while the speaker is talking.
    fn barge_bar(&self, far: f32) -> f32 {
        self.config.barge_min_rms.max(far * self.config.barge_ratio)
    }

    fn pending_frame(&mut self, window: Window, onset: PendingOnset, out: &mut Vec<Segment>) {
        let PendingOnset {
            mut hits,
            mut buffered,
            barge_in,
        } = onset;
        let extra = if barge_in {
            self.config.barge_onset_extra
        } else {
            0
        };
        let need = self.config.onset_voiced_frames + extra;
        let window_frames = self.config.onset_window_frames + extra;
        hits.push_back(self.onset_match(window, barge_in));
        while hits.len() > usize::from(window_frames) {
            hits.pop_front();
        }
        buffered.push(window.frame);
        let count = hits.iter().filter(|hit| **hit).count() as u16;
        if count >= need {
            self.open(count, &buffered, out);
            return;
        }
        if Self::impossible(&hits, buffered.len(), need, window_frames) {
            for frame in buffered {
                self.push_pre_roll(frame);
            }
            return;
        }
        self.state = GateState::Pending {
            hits,
            buffered,
            barge_in,
        };
    }

    /// Whether the remaining window can no longer hold enough voiced frames.
    fn impossible(hits: &VecDeque<bool>, buffered: usize, need: u16, window: u16) -> bool {
        let misses = hits.iter().rev().take_while(|hit| !**hit).count();
        let tolerated = usize::from(window.saturating_sub(need));
        buffered >= usize::from(window) || misses > tolerated || hits.iter().all(|hit| !*hit)
    }

    fn open(&mut self, voiced: u16, buffered: &[Frame], out: &mut Vec<Segment>) {
        out.push(Segment::Start {
            diagnostic: self.diagnostic,
        });
        let pre_roll = std::mem::take(&mut self.pre_roll);
        for frame in pre_roll {
            self.push_audio(&frame, out);
        }
        for frame in buffered {
            self.push_audio(frame, out);
        }
        self.state = GateState::Active {
            voiced_frames: voiced,
            silence_frames: 0,
            active_frames: buffered.len() as u16,
            tail: VecDeque::new(),
            speculative_sent: false,
        };
    }

    fn active_frame(
        &mut self,
        window: Window,
        utterance: ActiveUtterance,
        early_commit: bool,
        out: &mut Vec<Segment>,
    ) {
        let ActiveUtterance {
            mut voiced,
            mut silence,
            active,
            mut tail,
            mut speculative_sent,
        } = utterance;
        let active_frames = active.saturating_add(1);
        if self.smoothed >= self.config.continue_score {
            while let Some(frame) = tail.pop_front() {
                self.push_audio(&frame, out);
            }
            self.push_audio(&window.frame, out);
            voiced = voiced.saturating_add(1);
            silence = 0;
            speculative_sent = false;
        } else {
            tail.push_back(window.frame);
            silence = silence.saturating_add(1);
            if !speculative_sent && self.speculate(voiced, silence, &mut tail, out) {
                speculative_sent = true;
            }
            if early_commit
                && speculative_sent
                && silence >= self.config.speculative_pause_frames
                && voiced >= self.config.min_utterance_voiced_frames
            {
                self.commit(tail, true, out);
                return;
            }
            if silence >= self.config.hangover_frames {
                self.hangover_end(voiced, tail, speculative_sent, out);
                return;
            }
        }
        let paused = silence >= self.config.soft_pause_frames
            && active_frames >= self.config.soft_max_frames;
        if paused || active_frames >= self.config.hard_max_frames {
            self.commit(tail, speculative_sent, out);
            return;
        }
        self.state = GateState::Active {
            voiced_frames: voiced,
            silence_frames: silence,
            active_frames,
            tail,
            speculative_sent,
        };
    }

    /// Sends the post-roll and reports the pause the recognizer may already
    /// treat as the end of a turn, so the host starts early.
    ///
    /// The frames it sends leave `tail`, so the commit that follows cannot send
    /// them twice: the host sees the same bytes either way.
    fn speculate(
        &mut self,
        voiced: u16,
        silence: u16,
        tail: &mut VecDeque<Frame>,
        out: &mut Vec<Segment>,
    ) -> bool {
        if !self.config.speculative
            || silence < self.config.speculative_pause_frames
            || voiced < self.config.min_utterance_voiced_frames
        {
            return false;
        }
        for _ in 0..self.config.post_roll_frames {
            let Some(frame) = tail.pop_front() else {
                break;
            };
            self.push_audio(&frame, out);
        }
        self.flush_chunks(out);
        self.flush_remaining(out);
        out.push(Segment::Speculative {
            diagnostic: self.diagnostic,
        });
        true
    }

    fn hangover_end(
        &mut self,
        voiced: u16,
        mut tail: VecDeque<Frame>,
        speculative_sent: bool,
        out: &mut Vec<Segment>,
    ) {
        if voiced >= self.config.min_utterance_voiced_frames {
            self.commit(tail, speculative_sent, out);
            return;
        }
        self.recycle(&mut tail);
        self.audio.clear();
        self.finish_utterance();
        out.push(Segment::Cancel);
    }

    /// Commits the utterance with the post-roll attached and recycles the rest.
    ///
    /// A speculative pause already sent the post-roll, so the commit only closes
    /// the stream and the host reuses the transcription it started early.
    fn commit(&mut self, mut tail: VecDeque<Frame>, post_roll_sent: bool, out: &mut Vec<Segment>) {
        if !post_roll_sent {
            for _ in 0..self.config.post_roll_frames {
                let Some(frame) = tail.pop_front() else {
                    break;
                };
                self.push_audio(&frame, out);
            }
        }
        self.flush_chunks(out);
        self.flush_remaining(out);
        self.finish_utterance();
        self.recycle(&mut tail);
        out.push(Segment::Commit {
            diagnostic: self.diagnostic,
        });
    }

    fn recycle(&mut self, tail: &mut VecDeque<Frame>) {
        for frame in tail.drain(..) {
            self.push_pre_roll(frame);
        }
    }

    fn push_pre_roll(&mut self, frame: Frame) {
        let cap = self.config.pre_roll_frames.max(1);
        while self.pre_roll.len() >= cap {
            self.pre_roll.pop_front();
        }
        self.pre_roll.push_back(frame);
    }

    fn push_audio(&mut self, frame: &Frame, out: &mut Vec<Segment>) {
        self.audio.extend_from_slice(frame);
        self.flush_chunks(out);
    }

    fn flush_chunks(&mut self, out: &mut Vec<Segment>) {
        while self.audio.len() >= CHUNK_SAMPLES {
            let pcm = encode(&self.audio[..CHUNK_SAMPLES]);
            self.audio.drain(..CHUNK_SAMPLES);
            out.push(Segment::Chunk {
                pcm,
                rate: VOICE_RATE,
                diagnostic: self.diagnostic,
            });
        }
    }

    fn flush_remaining(&mut self, out: &mut Vec<Segment>) {
        if self.audio.is_empty() {
            return;
        }
        let pcm = encode(&self.audio);
        self.audio.clear();
        out.push(Segment::Chunk {
            pcm,
            rate: VOICE_RATE,
            diagnostic: self.diagnostic,
        });
    }
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.;
    }
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block size that is not a whole number of frames, like a real drain.
    const BLOCK: usize = 1_600;
    /// `f64` constants the synthetic signals use.
    const TAU: f64 = std::f64::consts::TAU;

    fn gate() -> VoiceGate {
        VoiceGate::with_preset(false, VadPreset::default())
    }

    /// A voiced vowel: a harmonic stack shaped by a 4 Hz syllable envelope.
    fn speech(samples: usize, amplitude: f64) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let time = index as f64 / f64::from(VOICE_RATE);
                let syllable = (TAU * 4.0 * time).sin().abs();
                let glide = 1.0 + 0.15 * (TAU * 1.3 * time).sin();
                let mut value = 0.;
                for (harmonic, weight) in [(1.0, 0.5), (2.0, 0.3), (3.0, 0.2), (5.0, 0.1)] {
                    value += weight * (TAU * 140.0 * harmonic * glide * time).sin();
                }
                (value * syllable * amplitude) as f32
            })
            .collect()
    }

    fn sine(samples: usize, amplitude: f64) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let phase = TAU * 220.0 * index as f64 / f64::from(VOICE_RATE);
                (phase.sin() * amplitude) as f32
            })
            .collect()
    }

    /// White noise from a fixed seed, so a burst is the same on every run.
    fn noise(samples: usize, amplitude: f32) -> Vec<f32> {
        let mut state = 0x1234_5678_u32;
        (0..samples)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((state >> 8) as f32 / 8_388_608.0 - 1.0) * amplitude
            })
            .collect()
    }

    fn seconds(value: u32) -> usize {
        VOICE_RATE as usize * value as usize
    }

    fn frames(value: usize) -> usize {
        value * VAD_FRAME_SAMPLES
    }

    fn feed(gate: &mut VoiceGate, signal: &[f32], far: f32, out: &mut Vec<Segment>) {
        feed_hinted(gate, signal, far, false, out);
    }

    /// Feeds one signal with the early-commit hint of the recognizer applied.
    fn feed_hinted(
        gate: &mut VoiceGate,
        signal: &[f32],
        far: f32,
        early_commit: bool,
        out: &mut Vec<Segment>,
    ) {
        for block in signal.chunks(BLOCK) {
            gate.push(
                Block {
                    samples: block,
                    hold: false,
                    automatic: true,
                    far,
                    early_commit,
                },
                out,
            );
        }
    }

    fn starts(out: &[Segment]) -> usize {
        out.iter()
            .filter(|segment| matches!(segment, Segment::Start { .. }))
            .count()
    }

    fn commits(out: &[Segment]) -> usize {
        out.iter()
            .filter(|segment| matches!(segment, Segment::Commit { .. }))
            .count()
    }

    fn cancels(out: &[Segment]) -> usize {
        out.iter()
            .filter(|segment| matches!(segment, Segment::Cancel))
            .count()
    }

    fn chunk_samples(out: &[Segment]) -> usize {
        out.iter()
            .filter_map(|segment| match segment {
                Segment::Chunk { pcm, .. } => Some(pcm.len() / 2),
                _ => None,
            })
            .sum()
    }

    #[test]
    fn a_pure_sine_is_rejected_as_a_single_tone() {
        let tone = sine(frames(40), 0.6);
        let frame: Frame = tone[frames(10)..frames(11)].try_into().unwrap();
        assert!(is_single_tone(&frame));
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &tone, 0.0, &mut out);
        assert_eq!(starts(&out), 0, "a steady tone must never open a utterance");
        assert!(!gate.active());
    }

    #[test]
    fn digital_silence_is_not_a_tone() {
        let silence: Frame = [0.; VAD_FRAME_SAMPLES];
        assert!(
            !is_single_tone(&silence),
            "silence has no centre power, so it cannot be a tone"
        );
    }

    #[test]
    fn speech_opens_and_commits_an_utterance() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        assert!(matches!(
            out.first(),
            Some(Segment::Start { diagnostic: false })
        ));
        assert!(gate.active());
        feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
        assert_eq!(starts(&out), 1);
        assert_eq!(commits(&out), 1);
        assert!(!gate.active());
        assert!(
            out.iter().any(|segment| matches!(
                segment,
                Segment::Chunk { pcm, rate, .. } if *rate == VOICE_RATE && !pcm.is_empty()
            )),
            "the audio is sent at the 16 kHz voice rate"
        );
    }

    #[test]
    fn a_second_utterance_opens_after_a_commit() {
        let mut gate = gate();
        let mut out = Vec::new();
        for utterance in 1..=3 {
            out.clear();
            feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
            assert_eq!(starts(&out), 1, "utterance {utterance} must open");
            assert_eq!(
                commits(&out),
                0,
                "utterance {utterance} stays open while the user speaks"
            );
            feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
            assert_eq!(commits(&out), 1, "utterance {utterance} must commit");
            assert!(!gate.active());
        }
    }

    #[test]
    fn a_short_noise_burst_never_opens_an_utterance() {
        let mut gate = gate();
        let mut out = Vec::new();
        let mut burst = noise(frames(3), 0.5);
        burst.extend(vec![0.; seconds(2)]);
        feed(&mut gate, &burst, 0.0, &mut out);
        assert_eq!(starts(&out), 0, "a click is shorter than the onset window");
        assert!(!gate.active());
    }

    #[test]
    fn a_burst_shorter_than_the_minimum_is_cancelled() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(frames(6), 0.3), 0.0, &mut out);
        assert_eq!(starts(&out), 1);
        feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
        assert_eq!(cancels(&out), 1, "too few voiced frames to keep");
        assert_eq!(commits(&out), 0);
        assert!(!gate.active());
    }

    #[test]
    fn a_dip_during_the_onset_still_opens() {
        let mut first = speech(frames(2), 0.3);
        first.extend(vec![0.; frames(2)]);
        first.extend(speech(frames(40), 0.3));
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &first, 0.0, &mut out);
        assert_eq!(
            starts(&out),
            1,
            "a voiceless plosive must not block the onset"
        );
    }

    #[test]
    fn a_mid_sentence_pause_keeps_the_utterance_open() {
        let mut signal = speech(seconds(1), 0.3);
        signal.extend(vec![0.; 450 * VOICE_RATE as usize / 1_000]);
        signal.extend(speech(seconds(1), 0.3));
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &signal, 0.0, &mut out);
        assert_eq!(
            starts(&out),
            1,
            "a 450 ms pause is shorter than the hangover"
        );
        assert_eq!(commits(&out), 0);
        assert!(gate.active());
    }

    #[test]
    fn trailing_silence_is_trimmed_to_the_post_roll() {
        let mut signal = speech(seconds(1), 0.3);
        let spoken = signal.len();
        signal.extend(vec![0.; seconds(2)]);
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &signal, 0.0, &mut out);
        assert_eq!(commits(&out), 1);
        let sent = chunk_samples(&out);
        assert!(
            sent < signal.len(),
            "the trailing silence must not be sent: {sent} of {}",
            signal.len()
        );
        let post_roll = 7 * VAD_FRAME_SAMPLES;
        assert!(
            sent <= spoken + post_roll + 2 * BLOCK,
            "the commit stops after the post-roll: {sent} vs {}",
            spoken + post_roll
        );
    }

    #[test]
    fn quiet_speech_opens_at_every_sensitivity() {
        for sensitivity in [VadSensitivity::Normal, VadSensitivity::High] {
            let mut gate = VoiceGate::with_preset(
                false,
                VadPreset {
                    sensitivity,
                    ..VadPreset::default()
                },
            );
            let mut out = Vec::new();
            feed(&mut gate, &speech(seconds(1), 0.02), 0.0, &mut out);
            assert_eq!(starts(&out), 1, "{sensitivity:?} must hear quiet speech");
            feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
            assert_eq!(commits(&out), 1, "{sensitivity:?} must commit");
        }
    }

    #[test]
    fn silence_does_not_freeze_the_detector() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
        assert_eq!(starts(&out), 0, "silence is not speech");
        feed(&mut gate, &sine(frames(40), 0.6), 0.0, &mut out);
        assert_eq!(starts(&out), 0, "a tone after silence is still a tone");
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        assert_eq!(
            starts(&out),
            1,
            "speech after silence and a tone must still open"
        );
    }

    #[test]
    fn far_end_playback_blocks_the_echo_but_not_the_user() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(1), 0.02), 0.02, &mut out);
        assert_eq!(starts(&out), 0, "the echo of the speaker is not the user");
        let mut louder = speech(seconds(1), 0.3);
        louder.extend(vec![0.; frames(2)]);
        louder.extend(speech(seconds(1), 0.3));
        feed(&mut gate, &louder, 0.02, &mut out);
        assert_eq!(starts(&out), 1, "louder speech barges in");
        feed(&mut gate, &vec![0.; seconds(2)], 0.02, &mut out);
        assert_eq!(commits(&out), 1, "the barge-in commits as one utterance");
    }

    #[test]
    fn a_long_monologue_commits_at_a_pause() {
        let mut gate = gate();
        let mut out = Vec::new();
        let talk = speech(frames(1_600), 0.3);
        feed(&mut gate, &talk, 0.0, &mut out);
        assert_eq!(
            commits(&out),
            0,
            "no pause yet, so the utterance stays open"
        );
        feed(&mut gate, &vec![0.; frames(200)], 0.0, &mut out);
        assert_eq!(commits(&out), 1, "the first natural pause commits");
        assert!(!gate.active());
        out.clear();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        assert_eq!(starts(&out), 1, "the next utterance still opens");
    }

    #[test]
    fn a_long_monologue_commits_at_the_hard_limit() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(frames(1_900), 0.3), 0.0, &mut out);
        assert_eq!(commits(&out), 1, "30 s of speech is committed");
        assert!(!gate.active());
        out.clear();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        assert_eq!(starts(&out), 1, "the gate keeps accepting speech");
    }

    #[test]
    fn a_held_utterance_streams_a_chunk_every_forty_milliseconds() {
        let mut gate = gate();
        let mut out = Vec::new();
        for _ in 0..25 {
            gate.push(
                Block {
                    samples: &[0.1; VAD_FRAME_SAMPLES],
                    hold: true,
                    automatic: false,
                    far: 0.0,
                    early_commit: false,
                },
                &mut out,
            );
        }
        assert!(matches!(out.first(), Some(Segment::Start { .. })));
        assert_eq!(
            chunk_samples(&out),
            10 * CHUNK_SAMPLES,
            "one chunk per 40 ms"
        );
        gate.push(
            Block {
                samples: &[0.1; VAD_FRAME_SAMPLES],
                hold: false,
                automatic: true,
                far: 0.0,
                early_commit: false,
            },
            &mut out,
        );
        assert!(matches!(out.last(), Some(Segment::Commit { .. })));
        assert!(!gate.active());
    }

    #[test]
    fn a_preset_round_trips_through_one_byte() {
        for sensitivity in [
            VadSensitivity::Low,
            VadSensitivity::Normal,
            VadSensitivity::High,
        ] {
            for pause in [VadPause::Short, VadPause::Normal, VadPause::Long] {
                for speculative in [true, false] {
                    let preset = VadPreset {
                        sensitivity,
                        pause,
                        speculative,
                    };
                    assert_eq!(VadPreset::decode(preset.encode()), preset);
                }
            }
        }
        assert_eq!(
            VadPreset::decode(0xff),
            VadPreset::default(),
            "unknown bits fall back to the default preset"
        );
        assert!(
            VadPreset::default().speculative,
            "the low-latency path is the default"
        );
    }

    /// The number of silence frames before the gate reports the pause early.
    const PAUSE: u16 = 14;

    fn speculative(out: &[Segment]) -> usize {
        out.iter()
            .filter(|segment| matches!(segment, Segment::Speculative { .. }))
            .count()
    }

    /// Speech, then `silence` frames of it, fed with the given preset.
    fn utterance(preset: VadPreset, silence: usize) -> (VoiceGate, Vec<Segment>) {
        let mut gate = VoiceGate::with_preset(false, preset);
        let mut out = Vec::new();
        let mut signal = speech(seconds(1), 0.3);
        signal.extend(vec![0.; frames(silence)]);
        feed(&mut gate, &signal, 0.0, &mut out);
        (gate, out)
    }

    #[test]
    fn a_pause_reports_speech_before_the_utterance_is_committed() {
        let (_gate, out) = utterance(VadPreset::default(), 60);
        assert_eq!(speculative(&out), 1, "the pause is reported once");
        assert_eq!(commits(&out), 1);
        let reported = out
            .iter()
            .position(|segment| matches!(segment, Segment::Speculative { .. }));
        let committed = out
            .iter()
            .position(|segment| matches!(segment, Segment::Commit { .. }));
        assert!(reported < committed, "the early report precedes the commit");
    }

    #[test]
    fn the_early_report_never_sends_the_post_roll_twice() {
        let plain = VadPreset {
            speculative: false,
            ..VadPreset::default()
        };
        let (_, speculative_out) = utterance(VadPreset::default(), 60);
        let (_, plain_out) = utterance(plain, 60);
        assert_eq!(speculative(&plain_out), 0, "the hint is off");
        assert_eq!(
            chunk_samples(&speculative_out),
            chunk_samples(&plain_out),
            "the host sees the same bytes and reuses the early transcription"
        );
    }

    #[test]
    fn speech_after_the_early_report_keeps_one_utterance() {
        let mut gate = gate();
        let mut out = Vec::new();
        let mut signal = speech(seconds(1), 0.3);
        signal.extend(vec![0.; frames(usize::from(PAUSE) + 2)]);
        feed(&mut gate, &signal, 0.0, &mut out);
        assert_eq!(speculative(&out), 1, "the pause is reported early");
        assert_eq!(commits(&out), 0, "the utterance is still open");
        let mut resumed = speech(seconds(1), 0.3);
        resumed.extend(vec![0.; seconds(2)]);
        feed(&mut gate, &resumed, 0.0, &mut out);
        assert_eq!(starts(&out), 1, "the resume continues the same utterance");
        assert_eq!(commits(&out), 1);
        assert!(!gate.active());
    }

    #[test]
    fn the_recognizer_hint_commits_at_the_pause() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        assert_eq!(commits(&out), 0, "nothing to commit yet");
        let silence = vec![0.; frames(usize::from(PAUSE) + 2)];
        feed_hinted(&mut gate, &silence, 0.0, true, &mut out);
        assert_eq!(speculative(&out), 1);
        assert_eq!(
            commits(&out),
            1,
            "the hint ends the utterance after the reported pause"
        );
        assert!(!gate.active());
        assert!(
            chunk_samples(&out) < silence.len() + seconds(1),
            "the hangover is skipped: {} samples",
            chunk_samples(&out)
        );
    }

    #[test]
    fn a_hint_without_a_reported_pause_waits_for_the_hangover() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        let silence = vec![0.; frames(usize::from(PAUSE) - 4)];
        feed_hinted(&mut gate, &silence, 0.0, true, &mut out);
        assert_eq!(speculative(&out), 0, "the pause is not long enough yet");
        assert_eq!(commits(&out), 0);
        assert!(gate.active(), "the utterance stays open");
    }

    #[test]
    fn a_preset_with_the_hint_off_never_reports_a_pause() {
        let preset = VadPreset {
            speculative: false,
            ..VadPreset::default()
        };
        let (gate, out) = utterance(preset, 60);
        assert_eq!(speculative(&out), 0);
        assert_eq!(commits(&out), 1);
        assert!(!gate.active());
    }
}
