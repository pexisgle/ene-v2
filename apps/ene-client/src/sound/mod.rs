//! Microphone capture, voice-activity detection and speaker playback.

mod capture;
mod playback;
mod vad;

pub(crate) use capture::Capture;
pub(crate) use playback::Playback;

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

/// How many transcribed phrases the diagnostic panel keeps.
const HISTORY_LIMIT: usize = 12;

/// The microphone state the audio callback pushes when it changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Meter {
    pub(crate) level: u32,
    pub(crate) held: bool,
    pub(crate) automatic: bool,
    pub(crate) diagnostic: bool,
    pub(crate) muted: bool,
    pub(crate) gate: bool,
}

impl Meter {
    /// True while the user is actually recording, so the meter is worth drawing.
    pub(crate) fn audible(self) -> bool {
        self.held || self.automatic || self.diagnostic || self.gate
    }
}

/// One slice of an utterance, produced by the capture callback.
pub(crate) enum Segment {
    Start {
        diagnostic: bool,
    },
    Chunk {
        pcm: Vec<u8>,
        rate: u32,
        diagnostic: bool,
    },
    Commit {
        diagnostic: bool,
    },
    Cancel,
}

/// Everything the audio callback hands to the network task.
pub(crate) enum VoiceEvent {
    Ready,
    Failed(String),
    State(Meter),
    Segment(Segment),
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
    pub bytes_sent: u64,
    pub stt_status: String,
    pub interim_text: String,
    pub history: Vec<String>,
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

    /// Records a final transcription, keeping the newest entries.
    pub(crate) fn remember(&mut self, text: String) {
        if text.trim().is_empty() {
            return;
        }
        self.history.push(text);
        if self.history.len() > HISTORY_LIMIT {
            let excess = self.history.len() - HISTORY_LIMIT;
            self.history.drain(..excess);
        }
    }

    pub(crate) fn clear_history(&mut self) {
        self.history.clear();
    }

    pub(crate) fn reset(&mut self) {
        self.mic_ready = false;
        self.gate_open = false;
        self.input_level = 0;
        self.bytes_sent = 0;
        self.interim_text.clear();
        self.clear_history();
    }

    /// True when only the level moved, so an idle meter stays out of the UI thread.
    pub(crate) fn differs_only_in_level(&self, other: &Self) -> bool {
        self.mic_ready == other.mic_ready
            && self.mic_error == other.mic_error
            && self.muted == other.muted
            && self.auto_vad == other.auto_vad
            && self.gate_open == other.gate_open
            && self.bytes_sent == other.bytes_sent
            && self.stt_status == other.stt_status
            && self.interim_text == other.interim_text
            && self.history == other.history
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
