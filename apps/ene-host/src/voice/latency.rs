//! Where a spoken turn's time goes.
//!
//! One trace follows a turn from the first captured sample to the first audio
//! the speaker hears, and reports the milliseconds between its milestones. It
//! records timings, flags and counts alone: no transcript, no prompt and no
//! credential ever reaches a log line, so a trace can be read and shared.

use std::time::Instant;

/// The milestones of one spoken turn, in the order they usually arrive.
#[derive(Debug)]
pub(crate) struct TurnTrace {
    started: Instant,
    stream_started: Option<Instant>,
    speculative_started: Option<Instant>,
    commit_received: Option<Instant>,
    stt_done: Option<(Instant, bool, bool)>,
    retrieve_done: Option<(Instant, bool)>,
    llm_first_token: Option<(Instant, bool)>,
    first_clause_queued: Option<(Instant, usize)>,
    tts_first_audio: Option<(Instant, bool, &'static str)>,
}

impl Default for TurnTrace {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnTrace {
    pub(crate) fn new() -> Self {
        Self::started_at(Instant::now())
    }

    fn started_at(started: Instant) -> Self {
        Self {
            started,
            stream_started: None,
            speculative_started: None,
            commit_received: None,
            stt_done: None,
            retrieve_done: None,
            llm_first_token: None,
            first_clause_queued: None,
            tts_first_audio: None,
        }
    }

    /// Capture began: the first sample of the turn is on its way.
    pub(crate) fn stream_started(&mut self) {
        self.stream_started = Some(Instant::now());
    }

    /// An interim pass began transcribing before the speaker stopped.
    pub(crate) fn speculative_started(&mut self) {
        self.speculative_started = Some(Instant::now());
    }

    /// The client said the turn is over, so its final transcript can be made.
    pub(crate) fn commit_received(&mut self) {
        self.commit_received = Some(Instant::now());
    }

    /// The final transcript arrived, with whether an interim pass had already
    /// produced it and whether it completed the turn.
    pub(crate) fn stt_done(&mut self, speculative_hit: bool, turn_complete: bool) {
        self.stt_done = Some((Instant::now(), speculative_hit, turn_complete));
    }

    /// Recall finished, with whether its answer came from an interim pass.
    pub(crate) fn retrieve_done(&mut self, speculative_hit: bool) {
        self.retrieve_done = Some((Instant::now(), speculative_hit));
    }

    /// The model produced its first token, with whether an interim pass had
    /// already started the answer.
    pub(crate) fn llm_first_token(&mut self, speculative_hit: bool) {
        self.llm_first_token = Some((Instant::now(), speculative_hit));
    }

    /// The first clause of `chars` characters went to the speech queue.
    pub(crate) fn first_clause_queued(&mut self, chars: usize) {
        self.first_clause_queued = Some((Instant::now(), chars));
    }

    /// The engine returned its first audio, with whether it came from the cache.
    pub(crate) fn tts_first_audio(&mut self, cache_hit: bool, adapter: &'static str) {
        self.tts_first_audio = Some((Instant::now(), cache_hit, adapter));
    }

    /// Milliseconds from the start of the turn, or `None` for a milestone that
    /// never came.
    fn since(&self, at: Option<Instant>) -> Option<u64> {
        at.map(|at| millis(at.duration_since(self.started)))
    }

    /// Writes the turn's timings as one structured log line.
    pub(crate) fn emit(&self) {
        tracing::info!(
            target: "ene_voice_latency",
            stream_ms = self.since(self.stream_started),
            speculative_ms = self.since(self.speculative_started),
            commit_ms = self.since(self.commit_received),
            stt_ms = self.since(self.stt_done.map(|(at, ..)| at)),
            stt_speculative_hit = self.stt_done.map(|(_, hit, _)| hit),
            stt_turn_complete = self.stt_done.map(|(_, _, complete)| complete),
            retrieve_ms = self.since(self.retrieve_done.map(|(at, _)| at)),
            retrieve_speculative_hit = self.retrieve_done.map(|(_, hit)| hit),
            llm_first_token_ms = self.since(self.llm_first_token.map(|(at, _)| at)),
            llm_speculative_hit = self.llm_first_token.map(|(_, hit)| hit),
            first_clause_ms = self.since(self.first_clause_queued.map(|(at, _)| at)),
            first_clause_chars = self.first_clause_queued.map(|(_, chars)| chars),
            tts_first_audio_ms = self.since(self.tts_first_audio.map(|(at, ..)| at)),
            tts_cache_hit = self.tts_first_audio.map(|(_, hit, _)| hit),
            tts_adapter = self.tts_first_audio.map(|(_, _, adapter)| adapter),
            total_ms = millis(self.started.elapsed()),
        );
    }
}

fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn every_milestone_is_measured_from_the_start_of_the_turn() {
        let start = Instant::now();
        let trace = TurnTrace {
            started: start,
            stream_started: Some(start + Duration::from_millis(20)),
            speculative_started: Some(start + Duration::from_millis(30)),
            commit_received: Some(start + Duration::from_millis(400)),
            stt_done: Some((start + Duration::from_millis(520), true, false)),
            retrieve_done: Some((start + Duration::from_millis(540), true)),
            llm_first_token: Some((start + Duration::from_millis(700), false)),
            first_clause_queued: Some((start + Duration::from_millis(820), 12)),
            tts_first_audio: Some((start + Duration::from_millis(910), false, "voicevox")),
        };
        assert_eq!(trace.since(trace.stream_started), Some(20));
        assert_eq!(trace.since(trace.commit_received), Some(400));
        assert_eq!(trace.since(trace.stt_done.map(|(at, ..)| at)), Some(520));
        assert_eq!(
            trace.since(trace.tts_first_audio.map(|(at, ..)| at)),
            Some(910)
        );
        assert_eq!(trace.first_clause_queued.map(|(_, chars)| chars), Some(12));
        assert_eq!(
            trace.tts_first_audio.map(|(_, _, adapter)| adapter),
            Some("voicevox")
        );
    }

    #[test]
    fn a_milestone_that_never_came_reports_nothing() {
        let trace = TurnTrace::started_at(Instant::now());
        let milestones = [
            trace.since(trace.stream_started),
            trace.since(trace.speculative_started),
            trace.since(trace.commit_received),
            trace.since(trace.stt_done.map(|(at, ..)| at)),
            trace.since(trace.retrieve_done.map(|(at, _)| at)),
            trace.since(trace.llm_first_token.map(|(at, _)| at)),
            trace.since(trace.first_clause_queued.map(|(at, _)| at)),
            trace.since(trace.tts_first_audio.map(|(at, ..)| at)),
        ];
        assert!(milestones.iter().all(Option::is_none));
        // An untouched turn still reports, with nothing but its own duration.
        trace.emit();
    }

    #[test]
    fn a_recorded_turn_reports_the_milestones_it_reached() {
        let mut trace = TurnTrace::new();
        trace.stream_started();
        trace.speculative_started();
        trace.commit_received();
        trace.stt_done(true, false);
        trace.retrieve_done(false);
        trace.llm_first_token(false);
        trace.first_clause_queued(24);
        trace.tts_first_audio(true, "voicevox");
        assert_eq!(
            trace.stt_done.map(|(_, hit, complete)| (hit, complete)),
            Some((true, false))
        );
        assert_eq!(trace.tts_first_audio.map(|(_, hit, _)| hit), Some(true));
        let milestones = [
            trace.since(trace.stream_started),
            trace.since(trace.speculative_started),
            trace.since(trace.commit_received),
            trace.since(trace.stt_done.map(|(at, ..)| at)),
            trace.since(trace.retrieve_done.map(|(at, _)| at)),
            trace.since(trace.llm_first_token.map(|(at, _)| at)),
            trace.since(trace.first_clause_queued.map(|(at, _)| at)),
            trace.since(trace.tts_first_audio.map(|(at, ..)| at)),
        ];
        assert!(milestones.iter().all(Option::is_some), "{milestones:?}");
        trace.emit();
    }
}
