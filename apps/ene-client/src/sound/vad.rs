//! Voice-activity gating: detector scoring, tone rejection and utterance
//! framing, with either speculative or Smart Turn end-of-turn detection.

use super::Segment;
use super::smart_turn::TurnPrediction;
use super::vad_engine::{EarshotVad, VadDetector};
use ene_core::mel::WINDOW_SAMPLES;
use ene_rpc::pcm::{VOICE_RATE, encode};
use std::collections::VecDeque;

/// The audio sent per chunk while an utterance is open: 640 samples, which is
/// 40 ms at 16 kHz.
pub(crate) const CHUNK_SAMPLES: usize = VOICE_RATE as usize / 25;
/// `earshot`'s score memory, the smoothing its own segmenter applies.
const SMOOTHING: f32 = 0.4;
/// A monologue commits at the first pause after 25 s instead of at 30 s.
const SOFT_MAX_FRAMES: u16 = 1562;
const SOFT_PAUSE_FRAMES: u16 = 13;
/// A monologue commits unconditionally after 30 s.
const HARD_MAX_FRAMES: u16 = 1875;
/// The pre-roll kept before the trigger, so the first word is not clipped.
const PRE_ROLL_MS: u32 = 256;
/// How much continued silence the gate waits before re-checking a pause that
/// Smart Turn held open.
const TURN_RECHECK_MS: u32 = 256;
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

/// One detector frame of 16 kHz audio, sized by the active detector.
type Frame = Vec<f32>;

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

/// How the gate decides an utterance is finished.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TurnMode {
    /// The Smart Turn model commits a paused utterance in one piece.
    #[default]
    SmartTurn,
    /// The classic hangover with speculative early recognition.
    Speculative,
}

/// The packed bit that carries [`VadPreset::speculative`].
const SPECULATIVE_BIT: u8 = 1 << 4;
/// The packed bit that carries [`VadPreset::aec_enabled`].
const AEC_BIT: u8 = 1 << 5;
/// The packed bit that carries [`VadPreset::turn_mode`].
const SMART_TURN_BIT: u8 = 1 << 6;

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
    /// Whether the echo canceller cleans the microphone before the detector.
    #[serde(default = "default_true")]
    pub(crate) aec_enabled: bool,
    /// How the gate decides an utterance is finished.
    #[serde(default)]
    pub(crate) turn_mode: TurnMode,
}

impl Default for VadPreset {
    fn default() -> Self {
        Self {
            sensitivity: VadSensitivity::default(),
            pause: VadPause::default(),
            speculative: default_true(),
            aec_enabled: default_true(),
            turn_mode: TurnMode::default(),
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
        let speculative = u8::from(self.speculative) * SPECULATIVE_BIT;
        let aec = u8::from(self.aec_enabled) * AEC_BIT;
        let smart_turn = u8::from(self.turn_mode == TurnMode::SmartTurn) * SMART_TURN_BIT;
        sensitivity | (pause << 2) | speculative | aec | smart_turn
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
        let turn_mode = if bits & SMART_TURN_BIT != 0 {
            TurnMode::SmartTurn
        } else {
            TurnMode::Speculative
        };
        Self {
            sensitivity,
            pause,
            speculative: bits & SPECULATIVE_BIT != 0,
            aec_enabled: bits & AEC_BIT != 0,
            turn_mode,
        }
    }
}

/// The Smart Turn tuning one pause preset selects.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TurnTuning {
    /// The pause that queues an end-of-turn evaluation.
    trigger_ms: u32,
    /// The probability above which the model's answer commits.
    threshold: f32,
    /// The silence that commits a hung utterance regardless of any answer.
    max_silence_ms: u32,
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
    pub(crate) soft_max_frames: u16,
    pub(crate) soft_pause_frames: u16,
    pub(crate) hard_max_frames: u16,
    pub(crate) far_floor: f32,
    pub(crate) barge_min_rms: f32,
    pub(crate) barge_ratio: f32,
    pub(crate) barge_onset_extra: u16,
    /// The Smart Turn tuning of the chosen pause preset.
    pub(crate) turn: TurnTuning,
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
        let (hangover_frames, post_roll_frames, turn) = match preset.pause {
            VadPause::Short => (
                28,
                7,
                TurnTuning {
                    trigger_ms: 224,
                    threshold: 0.42,
                    max_silence_ms: 1400,
                },
            ),
            VadPause::Normal => (
                40,
                7,
                TurnTuning {
                    trigger_ms: 288,
                    threshold: 0.50,
                    max_silence_ms: 2000,
                },
            ),
            VadPause::Long => (
                62,
                10,
                TurnTuning {
                    trigger_ms: 384,
                    threshold: 0.62,
                    max_silence_ms: 3000,
                },
            ),
        };
        Self {
            hangover_frames,
            post_roll_frames,
            speculative: preset.speculative,
            turn,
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
            soft_max_frames: SOFT_MAX_FRAMES,
            soft_pause_frames: SOFT_PAUSE_FRAMES,
            hard_max_frames: HARD_MAX_FRAMES,
            far_floor: FAR_FLOOR,
            barge_min_rms: BARGE_MIN_RMS,
            barge_ratio: BARGE_RATIO,
            barge_onset_extra: BARGE_ONSET_EXTRA,
            turn: TurnTuning {
                trigger_ms: 288,
                threshold: 0.50,
                max_silence_ms: 2000,
            },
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
        /// The generation of the end-of-turn evaluation in flight.
        turn_flight: Option<u64>,
        /// The silence at which the next evaluation is queued after a hold.
        turn_recheck: Option<u16>,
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
    turn_flight: Option<u64>,
    turn_recheck: Option<u16>,
}

/// The bookkeeping one silent frame may rewrite, borrowed in place.
struct PauseBook<'a> {
    tail: &'a mut VecDeque<Frame>,
    speculative_sent: &'a mut bool,
    turn_flight: &'a mut Option<u64>,
    turn_recheck: &'a mut Option<u16>,
}

/// One frame and the levels that judge it.
#[derive(Clone, Copy)]
struct Window<'a> {
    frame: &'a [f32],
    rms: f32,
    far: f32,
}

/// Frames the microphone signal into utterances at the 16 kHz voice rate.
///
/// The gate starts on the bundled [`EarshotVad`] and hot-swaps to Silero once
/// the pinned models arrive, which is why every buffer is sized by the active
/// detector instead of a constant.
pub(crate) struct VoiceGate {
    detector: Box<dyn VadDetector>,
    /// A detector that arrived mid-utterance, applied when the gate is idle.
    pending_detector: Option<Box<dyn VadDetector>>,
    frame_samples: usize,
    frame_ms: u32,
    pre_roll_frames: usize,
    preset: VadPreset,
    config: VadConfig,
    state: GateState,
    diagnostic: bool,
    /// Whether the Smart Turn model is loaded and may decide utterances.
    smart_turn_available: bool,
    /// The utterance generation an in-flight evaluation answers for.
    generation: u64,
    smoothed: f32,
    peak: f32,
    pending: VecDeque<f32>,
    pre_roll: VecDeque<Frame>,
    audio: Vec<f32>,
    /// The utterance's rolling audio, capped at the Smart Turn window.
    history: VecDeque<f32>,
}

/// The frame geometry one detector implies: its size, its duration in
/// milliseconds, and how many frames the pre-roll keeps.
fn frame_geometry(frame_samples: usize) -> (usize, u32, usize) {
    let frame_samples = frame_samples.max(1);
    let frame_ms = (frame_samples as u32 * 1_000 / VOICE_RATE).max(1);
    let pre_roll = PRE_ROLL_MS.div_ceil(frame_ms) as usize;
    (frame_samples, frame_ms, pre_roll)
}

/// How many frames of continued silence precede a re-check after a hold.
fn recheck_frames(frame_ms: u32) -> u16 {
    TURN_RECHECK_MS.div_ceil(frame_ms).max(1) as u16
}

impl VoiceGate {
    pub(crate) fn with_preset(diagnostic: bool, preset: VadPreset) -> Self {
        Self::with_detector(diagnostic, preset, Box::new(EarshotVad::new()))
    }

    /// Builds the gate around a specific detector, so tests can inject one.
    pub(crate) fn with_detector(
        diagnostic: bool,
        preset: VadPreset,
        detector: Box<dyn VadDetector>,
    ) -> Self {
        let (frame_samples, frame_ms, pre_roll_frames) = frame_geometry(detector.frame_samples());
        Self {
            detector,
            pending_detector: None,
            frame_samples,
            frame_ms,
            pre_roll_frames,
            preset,
            config: VadConfig::from_preset(preset),
            state: GateState::Idle,
            diagnostic,
            smart_turn_available: false,
            generation: 0,
            smoothed: 0.0,
            peak: PEAK_FLOOR,
            pending: VecDeque::with_capacity(2_048),
            pre_roll: VecDeque::new(),
            audio: Vec::with_capacity(CHUNK_SAMPLES * 2),
            history: VecDeque::new(),
        }
    }

    /// The active detector's frame size in samples, for the tests.
    #[cfg(test)]
    pub(crate) fn frame_samples(&self) -> usize {
        self.frame_samples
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
    }

    pub(crate) fn set_diagnostic(&mut self, diagnostic: bool) {
        if !self.active() {
            self.diagnostic = diagnostic;
        }
    }

    /// Swaps in a detector that arrived while audio was flowing.
    ///
    /// An idle gate adopts it at once; an open utterance keeps its own frame
    /// size until it finishes, so mid-sentence speech is never re-framed.
    pub(crate) fn swap_detector(&mut self, detector: Box<dyn VadDetector>) {
        if matches!(self.state, GateState::Idle) {
            self.adopt_detector(detector);
        } else {
            self.pending_detector = Some(detector);
        }
    }

    /// Whether the Smart Turn model may decide the end of an utterance.
    pub(crate) fn set_smart_turn_available(&mut self, available: bool) {
        self.smart_turn_available = available;
    }

    /// Adopts a detector, resizing every frame buffer to match it.
    fn adopt_detector(&mut self, detector: Box<dyn VadDetector>) {
        let (frame_samples, frame_ms, pre_roll_frames) = frame_geometry(detector.frame_samples());
        self.frame_samples = frame_samples;
        self.frame_ms = frame_ms;
        self.pre_roll_frames = pre_roll_frames;
        self.detector = detector;
        self.detector.reset();
        self.pending.clear();
        self.pre_roll.clear();
        self.smoothed = 0.0;
        self.peak = PEAK_FLOOR;
    }

    /// Whether the Smart Turn model decides this utterance's end.
    fn smart_turn_enabled(&self) -> bool {
        self.preset.turn_mode == TurnMode::SmartTurn && self.smart_turn_available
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
        self.history.clear();
        self.smoothed = 0.0;
        self.peak = PEAK_FLOOR;
        self.detector.reset();
        self.apply_pending_detector();
    }

    /// Ends an utterance in place: the detector, the pre-roll and the samples
    /// that are not yet a whole frame all survive, so the next onset is judged
    /// on continuous audio.
    fn finish_utterance(&mut self) {
        self.state = GateState::Idle;
        self.audio.clear();
        self.history.clear();
        self.apply_pending_detector();
    }

    /// Installs a detector that was queued while an utterance was open.
    fn apply_pending_detector(&mut self) {
        if let Some(detector) = self.pending_detector.take() {
            self.adopt_detector(detector);
        }
    }

    fn hold(&mut self, samples: &[f32], out: &mut Vec<Segment>) {
        if !self.active() {
            self.audio.clear();
            out.push(Segment::Start {
                diagnostic: self.diagnostic,
                batch_only: false,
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
            turn_detect_ms: 0,
        });
    }

    fn frames(&mut self, samples: &[f32], far: f32, early_commit: bool, out: &mut Vec<Segment>) {
        self.pending.extend(samples.iter().copied());
        while self.pending.len() >= self.frame_samples {
            let frame: Frame = self.pending.drain(..self.frame_samples).collect();
            self.frame(&frame, far, early_commit, out);
        }
    }

    fn frame(&mut self, frame: &[f32], far: f32, early_commit: bool, out: &mut Vec<Segment>) {
        let (score, rms) = self.score(frame);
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
                turn_flight,
                turn_recheck,
            } => {
                let utterance = ActiveUtterance {
                    voiced: voiced_frames,
                    silence: silence_frames,
                    active: active_frames,
                    tail,
                    speculative_sent,
                    turn_flight,
                    turn_recheck,
                };
                self.active_frame(window, utterance, early_commit, out);
            }
            GateState::Forced => self.hold(window.frame, out),
        }
    }

    /// Scores one frame, returning the gated score and the raw RMS.
    ///
    /// The detector always sees every frame: its own window and state must keep
    /// moving, or the next utterance starts blind. The bounded gain only scales
    /// the copy handed to the detector, never the PCM buffered for speech
    /// recognition.
    fn score(&mut self, frame: &[f32]) -> (f32, f32) {
        let rms = rms(frame);
        self.peak = if rms > self.peak {
            self.peak + PEAK_ATTACK * (rms - self.peak)
        } else {
            self.peak * (1.0 - PEAK_RELEASE)
        };
        self.peak = self.peak.clamp(PEAK_FLOOR, 1.0);
        let gain = (VAD_GAIN_TARGET / self.peak).clamp(1.0, self.config.max_vad_gain.max(1.0));
        let mut scaled: Frame = frame.to_vec();
        for sample in &mut scaled {
            *sample = if sample.is_finite() {
                (*sample * gain).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        let raw = self.detector.predict(&scaled);
        let rejected = rms < self.config.min_rms || is_single_tone(frame);
        (if rejected { 0.0 } else { raw }, rms)
    }

    fn idle_frame(&mut self, window: Window<'_>) {
        let far_active = window.far > self.config.far_floor;
        if !self.onset_match(window, far_active) {
            self.push_pre_roll(window.frame);
            return;
        }
        // The trigger frame belongs to the onset buffer, never to both buffers.
        self.state = GateState::Pending {
            hits: VecDeque::from([true]),
            buffered: vec![window.frame.to_vec()],
            barge_in: far_active,
        };
    }

    /// Whether one frame is strong enough to start, or to extend, an onset.
    fn onset_match(&self, window: Window<'_>, barge_in: bool) -> bool {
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

    fn pending_frame(&mut self, window: Window<'_>, onset: PendingOnset, out: &mut Vec<Segment>) {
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
        buffered.push(window.frame.to_vec());
        let count = hits.iter().filter(|hit| **hit).count() as u16;
        if count >= need {
            self.open(count, &buffered, out);
            return;
        }
        if Self::impossible(&hits, buffered.len(), need, window_frames) {
            for frame in buffered {
                self.push_pre_roll(&frame);
            }
            return;
        }
        self.state = GateState::Pending {
            hits,
            buffered,
            barge_in,
        }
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
            batch_only: self.smart_turn_enabled(),
        });
        self.history.clear();
        let pre_roll = std::mem::take(&mut self.pre_roll);
        for frame in pre_roll.iter().chain(buffered) {
            self.push_audio(frame, out);
            self.remember(frame);
        }
        self.state = GateState::Active {
            voiced_frames: voiced,
            silence_frames: 0,
            active_frames: buffered.len() as u16,
            tail: VecDeque::new(),
            speculative_sent: false,
            turn_flight: None,
            turn_recheck: None,
        };
    }

    fn active_frame(
        &mut self,
        window: Window<'_>,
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
            mut turn_flight,
            mut turn_recheck,
        } = utterance;
        self.remember(window.frame);
        let active_frames = active.saturating_add(1);
        if self.smoothed >= self.config.continue_score {
            while let Some(frame) = tail.pop_front() {
                self.push_audio(&frame, out);
            }
            self.push_audio(window.frame, out);
            voiced = voiced.saturating_add(1);
            silence = 0;
            speculative_sent = false;
            if turn_flight.is_some() {
                // Speech resumed before the verdict landed: it is stale.
                self.generation = self.generation.wrapping_add(1);
            }
            turn_flight = None;
            turn_recheck = None;
        } else {
            tail.push_back(window.frame.to_vec());
            silence = silence.saturating_add(1);
            if self.pause_frame(
                voiced,
                silence,
                early_commit,
                PauseBook {
                    tail: &mut tail,
                    speculative_sent: &mut speculative_sent,
                    turn_flight: &mut turn_flight,
                    turn_recheck: &mut turn_recheck,
                },
                out,
            ) {
                return;
            }
        }
        let paused = silence >= self.config.soft_pause_frames
            && active_frames >= self.config.soft_max_frames;
        if paused || active_frames >= self.config.hard_max_frames {
            self.commit(tail, speculative_sent, 0, out);
            return;
        }
        self.state = GateState::Active {
            voiced_frames: voiced,
            silence_frames: silence,
            active_frames,
            tail,
            speculative_sent,
            turn_flight,
            turn_recheck,
        };
    }

    /// Handles one silent frame, reporting whether the utterance just ended.
    fn pause_frame(
        &mut self,
        voiced: u16,
        silence: u16,
        early_commit: bool,
        book: PauseBook<'_>,
        out: &mut Vec<Segment>,
    ) -> bool {
        if self.smart_turn_enabled() {
            self.smart_pause(voiced, silence, book, out)
        } else {
            self.speculative_pause(voiced, silence, early_commit, book, out)
        }
    }

    /// Handles one silent frame while Smart Turn decides the utterance.
    fn smart_pause(
        &mut self,
        voiced: u16,
        silence: u16,
        book: PauseBook<'_>,
        out: &mut Vec<Segment>,
    ) -> bool {
        let PauseBook {
            tail,
            turn_flight,
            turn_recheck,
            ..
        } = book;
        if voiced < self.config.min_utterance_voiced_frames {
            if silence >= self.config.hangover_frames {
                let tail = std::mem::take(tail);
                self.hangover_end(voiced, tail, false, out);
                return true;
            }
            return false;
        }
        let silence_ms = u64::from(silence) * u64::from(self.frame_ms);
        if turn_flight.is_none() {
            let due = match *turn_recheck {
                Some(at) => silence >= at,
                None => silence_ms >= u64::from(self.config.turn.trigger_ms),
            };
            if due {
                let audio: Vec<f32> = self.history.iter().copied().collect();
                out.push(Segment::TurnEval {
                    generation: self.generation,
                    audio,
                });
                *turn_flight = Some(self.generation);
                *turn_recheck = None;
                return false;
            }
        }
        if silence_ms >= u64::from(self.config.turn.max_silence_ms) {
            let tail = std::mem::take(tail);
            self.commit(tail, false, 0, out);
            return true;
        }
        false
    }

    /// Handles one silent frame while the gate speculates instead.
    fn speculative_pause(
        &mut self,
        voiced: u16,
        silence: u16,
        early_commit: bool,
        book: PauseBook<'_>,
        out: &mut Vec<Segment>,
    ) -> bool {
        let PauseBook {
            tail,
            speculative_sent,
            ..
        } = book;
        if !*speculative_sent && self.speculate(voiced, silence, tail, out) {
            *speculative_sent = true;
        }
        if early_commit
            && *speculative_sent
            && silence >= self.config.speculative_pause_frames
            && voiced >= self.config.min_utterance_voiced_frames
        {
            let tail = std::mem::take(tail);
            self.commit(tail, true, 0, out);
            return true;
        }
        if silence >= self.config.hangover_frames {
            let tail = std::mem::take(tail);
            self.hangover_end(voiced, tail, *speculative_sent, out);
            return true;
        }
        false
    }

    /// Applies a finished end-of-turn evaluation.
    ///
    /// A verdict whose generation the gate has moved past is dropped, so a
    /// speaker who resumed mid-evaluation is never cut off by their own pause.
    /// A hold keeps the utterance open and re-checks after the next slice of
    /// continued silence.
    pub(crate) fn on_turn_result(
        &mut self,
        generation: u64,
        prediction: TurnPrediction,
        out: &mut Vec<Segment>,
    ) {
        let state = std::mem::replace(&mut self.state, GateState::Idle);
        let verdict = match state {
            GateState::Active {
                voiced_frames,
                silence_frames,
                active_frames,
                tail,
                speculative_sent,
                turn_flight,
                turn_recheck,
            } => Some((
                GateState::Active {
                    voiced_frames,
                    silence_frames,
                    active_frames,
                    tail,
                    speculative_sent,
                    turn_flight,
                    turn_recheck,
                },
                turn_flight,
            )),
            // Forced, idle or still waiting for an onset: nothing to apply,
            // so the state goes straight back where it was.
            other => {
                self.state = other;
                None
            }
        };
        let Some((restore, turn_flight)) = verdict else {
            return;
        };
        if turn_flight != Some(generation) {
            // A verdict the gate already cancelled.
            self.state = restore;
            return;
        }
        if prediction.probability >= self.config.turn.threshold {
            let tail = active_tail(restore);
            self.commit(tail, false, prediction.latency_ms, out);
            return;
        }
        // A mid-sentence pause: listen on, and ask again after 256 ms more.
        self.state = match restore {
            GateState::Active {
                voiced_frames,
                silence_frames,
                active_frames,
                tail,
                speculative_sent,
                ..
            } => {
                let recheck = silence_frames.saturating_add(recheck_frames(self.frame_ms));
                GateState::Active {
                    voiced_frames,
                    silence_frames,
                    active_frames,
                    tail,
                    speculative_sent,
                    turn_flight: None,
                    turn_recheck: Some(recheck),
                }
            }
            // Only an active gate ever holds a verdict in flight, so this
            // branch simply keeps whatever state it was handed.
            other => other,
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
            self.commit(tail, speculative_sent, 0, out);
            return;
        }
        self.recycle(&mut tail);
        self.audio.clear();
        self.finish_utterance();
        out.push(Segment::Cancel);
    }

    /// Commits the utterance with the post-roll attached and recycles the rest.
    ///
    /// A speculative pause already sent the post-roll, so the commit only
    /// closes the stream and the host reuses the transcription it started
    /// early.
    fn commit(
        &mut self,
        mut tail: VecDeque<Frame>,
        post_roll_sent: bool,
        turn_detect_ms: u32,
        out: &mut Vec<Segment>,
    ) {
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
            turn_detect_ms,
        });
    }

    fn recycle(&mut self, tail: &mut VecDeque<Frame>) {
        for frame in tail.drain(..) {
            self.push_pre_roll(&frame);
        }
    }

    fn push_pre_roll(&mut self, frame: &[f32]) {
        while self.pre_roll.len() >= self.pre_roll_frames.max(1) {
            self.pre_roll.pop_front();
        }
        self.pre_roll.push_back(frame.to_vec());
    }

    fn push_audio(&mut self, frame: &[f32], out: &mut Vec<Segment>) {
        self.audio.extend_from_slice(frame);
        self.flush_chunks(out);
    }

    /// Keeps the utterance's rolling audio capped at the Smart Turn window.
    fn remember(&mut self, frame: &[f32]) {
        self.history.extend(frame.iter().copied());
        let excess = self.history.len().saturating_sub(WINDOW_SAMPLES);
        self.history.drain(..excess);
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

/// Takes the tail back out of a restored active state.
fn active_tail(state: GateState) -> VecDeque<Frame> {
    match state {
        GateState::Active { tail, .. } => tail,
        _ => VecDeque::new(),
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
    use crate::sound::smart_turn::TurnPrediction;

    /// A block size that is not a whole number of frames, like a real drain.
    const BLOCK: usize = 1_600;
    /// `f64` constants the synthetic signals use.
    const TAU: f64 = std::f64::consts::TAU;

    /// A detector that scores by level, so the gate's framing is what the
    /// tests observe instead of a real model's mood.
    struct MockVad {
        frame: usize,
        resets: std::sync::atomic::AtomicUsize,
    }

    impl MockVad {
        fn boxed(frame: usize) -> Box<Self> {
            Box::new(Self {
                frame,
                resets: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    impl VadDetector for MockVad {
        fn frame_samples(&self) -> usize {
            self.frame
        }

        fn predict(&mut self, frame: &[f32]) -> f32 {
            if rms(frame) > 0.01 { 1.0 } else { 0.0 }
        }

        fn reset(&mut self) {
            self.resets
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn gate() -> VoiceGate {
        VoiceGate::with_preset(false, VadPreset::default())
    }

    /// A gate with a deterministic 512-sample detector and Smart Turn armed.
    fn smart_gate() -> VoiceGate {
        let mut gate = VoiceGate::with_detector(false, VadPreset::default(), MockVad::boxed(512));
        gate.set_smart_turn_available(true);
        gate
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

    fn millis(value: u32) -> usize {
        VOICE_RATE as usize * value as usize / 1_000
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

    /// The generations and audio lengths of every queued evaluation.
    fn turn_evals(out: &[Segment]) -> Vec<(u64, usize)> {
        out.iter()
            .filter_map(|segment| match segment {
                Segment::TurnEval {
                    generation, audio, ..
                } => Some((*generation, audio.len())),
                _ => None,
            })
            .collect()
    }

    /// The generation of the single queued evaluation, if there is exactly one.
    fn one_eval(out: &[Segment]) -> u64 {
        let [(generation, _)] = turn_evals(out)[..] else {
            panic!("exactly one evaluation was expected");
        };
        generation
    }

    /// Speech, then a pause long enough to queue an evaluation.
    fn feed_pause(gate: &mut VoiceGate, out: &mut Vec<Segment>) {
        feed(gate, &speech(seconds(1), 0.3), 0.0, out);
        feed(gate, &vec![0.; seconds(1)], 0.0, out);
    }

    #[test]
    fn a_pure_sine_is_rejected_as_a_single_tone() {
        let tone = sine(seconds(2), 0.6);
        assert!(is_single_tone(&tone[256..512]));
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &tone, 0.0, &mut out);
        assert_eq!(starts(&out), 0, "a steady tone must never open a utterance");
        assert!(!gate.active());
    }

    #[test]
    fn digital_silence_is_not_a_tone() {
        let silence = [0.; 256];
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
            Some(Segment::Start {
                diagnostic: false,
                batch_only: false
            })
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
        let mut burst = noise(256 * 3, 0.5);
        burst.extend(vec![0.; seconds(2)]);
        feed(&mut gate, &burst, 0.0, &mut out);
        assert_eq!(starts(&out), 0, "a click is shorter than the onset window");
        assert!(!gate.active());
    }

    #[test]
    fn a_burst_shorter_than_the_minimum_is_cancelled() {
        let mut gate = gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(256 * 6, 0.3), 0.0, &mut out);
        assert_eq!(starts(&out), 1);
        feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
        assert_eq!(cancels(&out), 1, "too few voiced frames to keep");
        assert_eq!(commits(&out), 0);
        assert!(!gate.active());
    }

    #[test]
    fn a_dip_during_the_onset_still_opens() {
        let mut first = speech(256 * 2, 0.3);
        first.extend(vec![0.; 256 * 2]);
        first.extend(speech(256 * 40, 0.3));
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
        signal.extend(vec![0.; millis(450)]);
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
        let post_roll = 7 * 256;
        assert!(
            sent <= spoken + post_roll + 2 * BLOCK,
            "the commit stops after the post-roll: {sent} vs {}",
            spoken + post_roll
        );
    }

    #[test]
    fn the_pre_roll_covers_exactly_the_last_quarter_second() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        let spoken = speech(seconds(1), 0.3);
        feed(&mut gate, &vec![0.; seconds(3)], 0.0, &mut out);
        feed(&mut gate, &spoken, 0.0, &mut out);
        assert_eq!(starts(&out), 1);
        let sent = chunk_samples(&out);
        assert!(
            sent > spoken.len(),
            "the pre-roll precedes the utterance: {sent} vs {}",
            spoken.len()
        );
        assert!(
            sent <= spoken.len() + millis(256) + 10 * 512 + BLOCK,
            "only the last 256 ms of pre-roll is kept: {sent}"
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
        feed(&mut gate, &sine(seconds(2), 0.6), 0.0, &mut out);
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
        louder.extend(vec![0.; 256 * 2]);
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
        let talk = speech(256 * 1_600, 0.3);
        feed(&mut gate, &talk, 0.0, &mut out);
        assert_eq!(
            commits(&out),
            0,
            "no pause yet, so the utterance stays open"
        );
        feed(&mut gate, &vec![0.; 256 * 200], 0.0, &mut out);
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
        feed(&mut gate, &speech(256 * 1_900, 0.3), 0.0, &mut out);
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
                    samples: &[0.1; 256],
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
                samples: &[0.1; 256],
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
                    for turn_mode in [TurnMode::SmartTurn, TurnMode::Speculative] {
                        let preset = VadPreset {
                            sensitivity,
                            pause,
                            speculative,
                            aec_enabled: true,
                            turn_mode,
                        };
                        assert_eq!(VadPreset::decode(preset.encode()), preset);
                    }
                }
            }
        }
        assert_eq!(
            VadPreset::decode(0xff),
            VadPreset::default(),
            "unknown bits fall back to the default preset"
        );
        assert!(VadPreset::default().speculative);
        assert!(VadPreset::default().aec_enabled);
        assert_eq!(VadPreset::default().turn_mode, TurnMode::SmartTurn);
        let without_aec = VadPreset {
            aec_enabled: false,
            ..VadPreset::default()
        };
        assert_eq!(VadPreset::decode(without_aec.encode()), without_aec);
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
        signal.extend(vec![0.; silence * 256]);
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
        signal.extend(vec![0.; usize::from(PAUSE) * 256 + 2 * 256]);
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
        let silence = vec![0.; usize::from(PAUSE) * 256 + 2 * 256];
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
        let silence = vec![0.; (usize::from(PAUSE) - 4) * 256];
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

    #[test]
    fn smart_turn_starts_batch_only_and_never_speculates() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed_pause(&mut gate, &mut out);
        assert_eq!(starts(&out), 1);
        assert!(matches!(
            out.first(),
            Some(Segment::Start {
                batch_only: true,
                ..
            })
        ));
        assert_eq!(speculative(&out), 0, "Smart Turn replaces the hint");
        assert_eq!(
            turn_evals(&out).len(),
            1,
            "the pause queues exactly one evaluation"
        );
        assert!(gate.active(), "the verdict has not arrived yet");
        assert_eq!(commits(&out), 0);
    }

    #[test]
    fn smart_turn_is_never_asked_during_speech() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(3), 0.3), 0.0, &mut out);
        assert_eq!(starts(&out), 1);
        assert!(
            turn_evals(&out).is_empty(),
            "continuous speech never asks about a turn"
        );
        // A pause shorter than the trigger stays silent too.
        out.clear();
        let mut short_pause = vec![0.; millis(200)];
        short_pause.extend(speech(seconds(1), 0.3));
        feed(&mut gate, &short_pause, 0.0, &mut out);
        assert!(
            turn_evals(&out).is_empty(),
            "a 200 ms pause is shorter than the 288 ms trigger"
        );
        assert!(gate.active());
    }

    #[test]
    fn a_complete_verdict_commits_with_its_latency() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed_pause(&mut gate, &mut out);
        let generation = one_eval(&out);
        gate.on_turn_result(
            generation,
            TurnPrediction {
                probability: 0.9,
                latency_ms: 42,
            },
            &mut out,
        );
        assert_eq!(commits(&out), 1);
        assert!(!gate.active());
        assert!(matches!(
            out.last(),
            Some(Segment::Commit {
                turn_detect_ms: 42,
                ..
            })
        ));
    }

    #[test]
    fn a_hold_keeps_listening_and_joins_the_follow_up_speech() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed_pause(&mut gate, &mut out);
        let first = one_eval(&out);
        gate.on_turn_result(
            first,
            TurnPrediction {
                probability: 0.1,
                latency_ms: 5,
            },
            &mut out,
        );
        assert_eq!(commits(&out), 0, "a hold keeps the utterance open");
        assert!(gate.active());
        // The speaker resumes, then pauses again: one utterance, two verdicts.
        let mut resumed = speech(seconds(1), 0.3);
        resumed.extend(vec![0.; seconds(1)]);
        feed(&mut gate, &resumed, 0.0, &mut out);
        assert_eq!(starts(&out), 1, "the follow-up is the same utterance");
        let evals = turn_evals(&out);
        assert_eq!(evals.len(), 2, "the second pause asks again");
        assert_eq!(
            evals[1].0, first,
            "a completed hold keeps the utterance's generation"
        );
        gate.on_turn_result(
            evals[1].0,
            TurnPrediction {
                probability: 0.9,
                latency_ms: 7,
            },
            &mut out,
        );
        assert_eq!(commits(&out), 1);
        assert!(!gate.active());
        assert!(matches!(
            out.last(),
            Some(Segment::Commit {
                turn_detect_ms: 7,
                ..
            })
        ));
    }

    #[test]
    fn a_stale_verdict_from_before_the_resume_is_ignored() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed_pause(&mut gate, &mut out);
        let stale = one_eval(&out);
        // The speaker resumes before the verdict lands.
        let mut resumed = speech(seconds(1), 0.3);
        resumed.extend(vec![0.; seconds(1)]);
        feed(&mut gate, &resumed, 0.0, &mut out);
        gate.on_turn_result(
            stale,
            TurnPrediction {
                probability: 0.9,
                latency_ms: 1,
            },
            &mut out,
        );
        assert_eq!(
            commits(&out),
            0,
            "a verdict the resume already cancelled must not commit"
        );
        assert!(gate.active());
        let evals = turn_evals(&out);
        assert_eq!(evals.len(), 2);
        assert_eq!(evals[1].0, stale + 1);
        gate.on_turn_result(
            evals[1].0,
            TurnPrediction {
                probability: 0.9,
                latency_ms: 3,
            },
            &mut out,
        );
        assert_eq!(commits(&out), 1);
    }

    #[test]
    fn a_hung_verdict_commits_at_the_silence_cap() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed_pause(&mut gate, &mut out);
        let _generation = one_eval(&out);
        // The verdict never arrives, so the safety cap ends the utterance.
        feed(&mut gate, &vec![0.; seconds(3)], 0.0, &mut out);
        assert_eq!(
            commits(&out),
            1,
            "two seconds of silence commit without a verdict"
        );
        assert!(!gate.active());
        assert!(matches!(
            out.last(),
            Some(Segment::Commit {
                turn_detect_ms: 0,
                ..
            })
        ));
    }

    #[test]
    fn a_hold_rechecks_after_a_quarter_second_of_more_silence() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed_pause(&mut gate, &mut out);
        let first = one_eval(&out);
        gate.on_turn_result(
            first,
            TurnPrediction {
                probability: 0.1,
                latency_ms: 2,
            },
            &mut out,
        );
        out.clear();
        feed(&mut gate, &vec![0.; millis(320)], 0.0, &mut out);
        assert_eq!(
            turn_evals(&out).len(),
            1,
            "256 ms of continued silence asks again"
        );
        assert_eq!(commits(&out), 0, "the utterance is still open");
    }

    #[test]
    fn a_too_short_burst_is_cancelled_in_smart_turn_mode_too() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(512 * 6, 0.3), 0.0, &mut out);
        assert_eq!(starts(&out), 1);
        feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
        assert!(
            turn_evals(&out).is_empty(),
            "a burst below the minimum never asks Smart Turn"
        );
        assert_eq!(cancels(&out), 1, "too few voiced frames to keep");
        assert_eq!(commits(&out), 0);
    }

    #[test]
    fn the_speculative_path_takes_over_while_the_models_are_missing() {
        let mut gate = smart_gate();
        gate.set_smart_turn_available(false);
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        // Without the model only the classic hangover can end the utterance,
        // which waits longer than the trigger the verdict would have used.
        feed(&mut gate, &vec![0.; seconds(2)], 0.0, &mut out);
        assert!(matches!(
            out.first(),
            Some(Segment::Start {
                batch_only: false,
                ..
            })
        ));
        assert_eq!(speculative(&out), 1, "the classic hint reports the pause");
        assert!(
            turn_evals(&out).is_empty(),
            "no evaluation is queued without the model"
        );
        assert_eq!(commits(&out), 1);
        assert!(matches!(
            out.last(),
            Some(Segment::Commit {
                turn_detect_ms: 0,
                ..
            })
        ));
    }

    #[test]
    fn a_detector_swap_mid_utterance_waits_for_the_utterance_to_end() {
        let mut gate = smart_gate();
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        assert_eq!(gate.frame_samples(), 512);
        gate.swap_detector(MockVad::boxed(256));
        assert_eq!(
            gate.frame_samples(),
            512,
            "an open utterance keeps its own framing"
        );
        assert!(gate.active());
        // The utterance ends, and only then does the new detector take over.
        gate.discard();
        assert_eq!(
            gate.frame_samples(),
            256,
            "an idle gate adopts the swapped detector"
        );
    }

    #[test]
    fn a_swapped_detector_frames_the_next_utterance() {
        let mut gate = VoiceGate::with_detector(false, VadPreset::default(), MockVad::boxed(512));
        assert_eq!(gate.frame_samples(), 512);
        gate.swap_detector(MockVad::boxed(256));
        assert_eq!(gate.frame_samples(), 256, "an idle gate swaps at once");
        let mut out = Vec::new();
        feed(&mut gate, &speech(seconds(1), 0.3), 0.0, &mut out);
        assert_eq!(starts(&out), 1, "the swapped detector still opens");
    }
}
