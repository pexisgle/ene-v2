//! Microphone capture, voice-activity detection and speaker playback.

mod aec;
mod capture;
mod model_assets;
mod playback;
mod smart_turn;
mod vad;
mod vad_engine;

pub(crate) use aec::FarEndBus;
pub(crate) use capture::Capture;
pub(crate) use model_assets::{
    OFFLINE_LABEL, PREPARING_LABEL, VoiceModelWiring, ensure_voice_models, load_voice_models,
    voice_model_wiring,
};
pub(crate) use playback::PlaybackHandle;
pub(crate) use vad::{TurnMode, VadPause, VadPreset, VadSensitivity};

use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32},
    },
};

/// A flag shared between the UI thread and an audio callback.
pub(crate) type Signal = Arc<AtomicBool>;
/// Packed `f32` bits of the far-end or near-end energy, shared with the UI.
pub(crate) type Amplitude = Arc<AtomicU32>;

/// The lip driver's gain, shared so near-end and far-end energy compare on one scale.
pub(crate) const LIP_GAIN: f32 = 5.0;

/// The microphone state the audio callback pushes when it changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Meter {
    pub level: u32,
    pub held: bool,
    pub automatic: bool,
    pub diagnostic: bool,
    pub muted: bool,
    pub gate: bool,
}

impl Meter {
    /// True while the user is actually recording, so the meter is worth drawing.
    pub(crate) fn audible(self) -> bool {
        self.held || self.automatic || self.diagnostic || self.gate
    }
}

/// One slice of an utterance, produced by the capture worker.
pub(crate) enum Segment {
    Start {
        diagnostic: bool,
        /// The utterance is recognized in one piece once its end is detected,
        /// so no interim transcription is worth streaming.
        batch_only: bool,
    },
    Chunk {
        pcm: Vec<u8>,
        rate: u32,
        diagnostic: bool,
    },
    /// The detector heard a pause: the audio so far is complete enough for the
    /// host to start recognizing, and the commit may follow with no new audio.
    Speculative {
        diagnostic: bool,
    },
    /// The detector heard a pause worth an end-of-turn evaluation: the capture
    /// worker hands this audio to the Smart Turn thread, whose answer comes
    /// back through [`Capture`]'s result channel, never this stream.
    TurnEval {
        generation: u64,
        audio: Vec<f32>,
    },
    Commit {
        diagnostic: bool,
        /// How long the end-of-turn evaluation took, or zero when the utterance
        /// ended without one.
        turn_detect_ms: u32,
    },
    Cancel,
}

/// Everything the audio callback hands to the network task.
pub(crate) enum VoiceEvent {
    Ready,
    Failed(String),
    State(Meter),
    Segment(Segment),
    /// The active engine changed, e.g. once the ONNX models finished loading.
    EngineStatus(String),
}

/// The voice pipeline state the desktop surfaces in the diagnostic UI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VoiceDiagnostics {
    pub mic_ready: bool,
    pub mic_error: Option<String>,
    pub muted: bool,
    pub input_level: u32,
    pub auto_vad: bool,
    pub gate_open: bool,
    pub engine_label: String,
    pub stt_status: String,
    pub interim_text: String,
}

impl VoiceDiagnostics {
    /// The one-line microphone state, borrowed unless it carries a device error.
    pub(crate) fn mic_status(&self) -> Cow<'static, str> {
        if let Some(error) = &self.mic_error {
            return Cow::Owned(error.clone());
        }
        if self.muted {
            return Cow::Borrowed("ミュート中");
        }
        if self.mic_ready {
            Cow::Borrowed("マイク準備完了")
        } else {
            Cow::Borrowed("マイク未接続")
        }
    }

    pub(crate) fn reset(&mut self) {
        self.mic_ready = false;
        self.gate_open = false;
        self.input_level = 0;
        self.interim_text.clear();
    }

    /// True when only the level moved, so an idle meter stays out of the UI thread.
    pub(crate) fn differs_only_in_level(&self, other: &Self) -> bool {
        self.mic_ready == other.mic_ready
            && self.mic_error == other.mic_error
            && self.muted == other.muted
            && self.auto_vad == other.auto_vad
            && self.gate_open == other.gate_open
            && self.engine_label == other.engine_label
            && self.stt_status == other.stt_status
            && self.interim_text == other.interim_text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_level_is_ignored_by_the_diff() {
        let before = VoiceDiagnostics::default();
        let louder = VoiceDiagnostics {
            input_level: 42,
            ..before.clone()
        };
        assert!(before.differs_only_in_level(&louder));
        let ready = VoiceDiagnostics {
            mic_ready: true,
            ..louder.clone()
        };
        assert!(!ready.differs_only_in_level(&louder));
        let swapped = VoiceDiagnostics {
            engine_label: model_assets::ENGINE_LABEL.to_owned(),
            ..louder.clone()
        };
        assert!(
            !louder.differs_only_in_level(&swapped),
            "an engine change must reach the UI thread"
        );
    }

    #[test]
    fn a_known_microphone_state_is_borrowed() {
        let idle = VoiceDiagnostics {
            mic_ready: true,
            ..VoiceDiagnostics::default()
        };
        assert!(matches!(idle.mic_status(), Cow::Borrowed("マイク準備完了")));
        let broken = VoiceDiagnostics {
            mic_error: Some("no device".into()),
            ..VoiceDiagnostics::default()
        };
        assert_eq!(
            broken.mic_status(),
            Cow::<str>::Owned("no device".to_owned())
        );
    }
}
