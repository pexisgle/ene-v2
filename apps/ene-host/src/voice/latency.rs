//! Where a spoken turn's time goes, counted from the moment the speaker
//! finished: the wait the listener notices.
//!
//! Every milestone reaches the log on its own line, with the milliseconds since
//! the speaker stopped talking. Milestones carry counts and flags alone: no
//! transcript, no prompt and no credential ever reaches a log line, so the
//! timings can be read and shared.

use std::time::Instant;

/// One turn's clock.
///
/// It is a plain value, so every job of the turn carries its own copy, and a
/// clock that times nothing is what a turn nobody times carries.
#[derive(Clone, Copy, Default)]
pub(crate) struct TurnClock(Option<Instant>);

/// The points of a turn that are worth timing, in the order they usually
/// arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Milestone {
    /// The final transcript arrived, reusing the one a pause already made.
    Transcribed { reused: bool },
    /// The turn opened with a draft made for its words.
    Drafted(bool),
    /// The head's memories are ready.
    Recalled,
    /// The quick reply produced its first text.
    QuickReplyText,
    /// The head produced its first text.
    HeadText,
    /// The first clause of an utterance went to the speech queue, of `chars`
    /// characters.
    ClauseQueued { chars: usize },
    /// The engine's first audio reached the device.
    FirstAudio,
    /// Playback found the device had nothing left to play.
    Underrun,
    /// The utterance ended.
    Finished,
}

impl TurnClock {
    /// Starts counting from now, which is when the speaker finished.
    pub(crate) fn start() -> Self {
        Self(Some(Instant::now()))
    }

    /// Records one milestone with the milliseconds since the turn started, or
    /// nothing at all for a turn nobody times.
    pub(crate) fn reached(self, milestone: Milestone) {
        let Some(started) = self.0 else {
            return;
        };
        tracing::info!(
            target: "ene_voice_latency",
            ?milestone,
            millis = started.elapsed().as_millis(),
        );
    }
}
