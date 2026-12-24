//! Speech and capture for the host's voice pipeline.
//!
//! A voice is resolved once into a [speaker](speaker), one
//! [utterance](utterance) owns the floor at a time, and an input stream is a
//! small [state machine](listener). Every engine's answer becomes samples at
//! [`WIRE_RATE`], and every recording reaches the transcription engine at
//! [`TRANSCRIPTION_RATE`].

pub(crate) mod latency;
pub(crate) mod listener;
mod speaker;
mod utterance;
pub(crate) mod voicevox;
pub(crate) mod wav;

pub(crate) use ene_rpc::pcm::WIRE_RATE;
pub(crate) use listener::{listen, transcribe};
pub(crate) use speaker::{Pcm, PhraseCache, Preparing, SpeechSetup, Voice, guide_settings};
pub(crate) use utterance::{Floor, open, say, speak, stop_speech};

/// The rate transcription engines expect, which the desktop capture path also
/// uses for voice-activity detection.
pub(crate) const TRANSCRIPTION_RATE: u32 = ene_rpc::pcm::VOICE_RATE;

/// The sample rates audio may arrive at, from an engine or a microphone.
const RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;

/// One piece of an utterance's audio, on its way to the device that plays it.
#[derive(Clone, Debug)]
pub(crate) struct AudioPacket {
    pub device_id: String,
    pub output: ene_rpc::AudioOutput,
}
