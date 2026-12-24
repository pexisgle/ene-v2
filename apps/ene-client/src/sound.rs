//! What the person says and hears: the microphone and the speaker.

mod ears;
mod gate;
mod speaker;
mod turn;

pub(crate) use ears::Ears;
pub(crate) use gate::{Detection, Pause, Sensitivity};
pub(crate) use speaker::Speaker;
pub(crate) use turn::prepare as prepare_judge;

use cpal::ErrorKind;

/// How likely some audio at the voice rate is what one looks for, from 0 to 1.
type Score = Box<dyn FnMut(&[f32]) -> f32 + Send>;

/// How a person is heard when they do not hold the microphone open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Not at all.
    #[default]
    PushToTalk,
    /// Whenever they speak.
    Automatic,
    /// Whenever they speak, once the microphone is no longer muted.
    Muted,
}

impl Mode {
    pub(crate) fn automatic(self) -> bool {
        self != Self::PushToTalk
    }

    /// Starts finding speech by itself, or stops.
    pub(crate) fn toggled(self) -> Self {
        match self {
            Self::PushToTalk => Self::Automatic,
            Self::Automatic | Self::Muted => Self::PushToTalk,
        }
    }

    /// Mutes the microphone that listens by itself, or lets it listen again.
    pub(crate) fn mute_toggled(self) -> Self {
        match self {
            Self::PushToTalk => Self::PushToTalk,
            Self::Automatic => Self::Muted,
            Self::Muted => Self::Automatic,
        }
    }
}

/// What the person holds the microphone open for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hold {
    /// Push-to-talk: a companion that is speaking stops at once.
    Talk,
    /// A microphone test, whose recording never leaves this device.
    Test,
}

/// One step of an utterance.
#[derive(Debug, PartialEq)]
pub(crate) enum Segment {
    Start {
        /// Set when the person opened the utterance by hand.
        held: Option<Hold>,
    },
    Chunk {
        pcm: Vec<u8>,
    },
    /// The speaker paused: everything so far was sent, and the host may
    /// recognize it before the commit.
    Pause,
    Commit,
    Cancel,
}

/// What the ears are doing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Hearing {
    pub mode: Mode,
    pub held: Option<Hold>,
    /// Why the microphone could not be used the last time.
    pub failure: Option<String>,
    /// How loud it is, from 0 to 100.
    pub level: u32,
    /// Whether an utterance is open.
    pub speech: bool,
    pub judge: Judge,
}

impl Hearing {
    /// Whether the microphone is open.
    pub(crate) fn listens(&self) -> bool {
        self.held.is_some() || self.mode == Mode::Automatic
    }
}

/// What tells whether a pause ends an utterance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Judge {
    /// Its length, until the model is there.
    #[default]
    Preparing,
    /// Its length, because the model could not be loaded.
    Silence,
    Model,
}

/// What became of the latest utterance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Recognition {
    #[default]
    Idle,
    Recording,
    Sending,
    Recognizing,
    Failed(&'static str),
}

/// The voice input as the desktop shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VoiceStatus {
    pub hearing: Hearing,
    pub recognition: Recognition,
    /// What the host has recognized of the utterance so far.
    pub interim: String,
}

/// What the ears tell, in the order it happened.
pub(crate) enum VoiceEvent {
    Hearing(Hearing),
    Segment(Segment),
}

/// Whether a stream is over after this error. The others report a glitch in a
/// stream that goes on.
fn ends_stream(error: &cpal::Error) -> bool {
    !matches!(
        error.kind(),
        ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied
    )
}

/// Adds `samples` to those left over from before, and takes every whole block of
/// `size` that they fill.
fn whole_blocks(rest: &mut Vec<f32>, samples: &[f32], size: usize) -> Vec<f32> {
    rest.extend_from_slice(samples);
    let whole = rest.len() - rest.len() % size;
    let left = rest.split_off(whole);
    std::mem::replace(rest, left)
}

fn rms(samples: &[f32]) -> f32 {
    let energy: f32 = samples.iter().map(|sample| sample * sample).sum();
    (energy / samples.len().max(1) as f32).sqrt()
}
