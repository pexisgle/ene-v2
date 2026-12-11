//! Where a spoken turn's time goes.
//!
//! One trace follows a turn from the first captured sample to the first audio
//! the speaker hears, and reports the milliseconds between its milestones. It
//! records timings, flags and counts alone: no transcript, no prompt and no
//! credential ever reaches a log line, so a trace can be read and shared.

use std::time::{Duration, Instant};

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
    /// The quick reply's first text, for the fast answer a spoken turn opens
    /// with.
    quick_reply_first_text: Option<Instant>,
    /// The head's first text, which follows the quick reply when there is one.
    head_first_text: Option<Instant>,
    first_clause_queued: Option<(Instant, usize)>,
    tts_first_audio: Option<(Instant, bool, &'static str)>,
    /// The longest the voice stayed silent between two sentences of a reply.
    tts_sentence_gap_max: Option<Duration>,
    /// How often playback found the device had nothing left to play.
    tts_underruns: u32,
    /// The client asked for one batch transcription at the commit, so no
    /// interim pass and no speculation ran while the speaker talked.
    batch_only: bool,
    /// What the client's turn detector took to decide the speaker was done,
    /// when it reported one.
    turn_detect_ms: Option<u32>,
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
            quick_reply_first_text: None,
            head_first_text: None,
            first_clause_queued: None,
            tts_first_audio: None,
            tts_sentence_gap_max: None,
            tts_underruns: 0,
            batch_only: false,
            turn_detect_ms: None,
        }
    }

    /// The client asked for one batch transcription at the commit, so the
    /// recognizer is saved for the turn's single final pass.
    pub(crate) fn set_batch_only(&mut self, batch_only: bool) {
        self.batch_only = batch_only;
    }

    /// Records what the client's turn detector took to decide the speaker was
    /// done. A detector that reports no time leaves the milestone empty.
    pub(crate) fn set_turn_detect_ms(&mut self, ms: u32) {
        self.turn_detect_ms = (ms > 0).then_some(ms);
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

    /// The quick reply produced its first text, before the head has answered.
    pub(crate) fn quick_reply_first_text(&mut self) {
        self.quick_reply_first_text = Some(Instant::now());
    }

    /// The head produced its first text, after the quick reply answered when
    /// the turn had one.
    pub(crate) fn head_first_text(&mut self) {
        self.head_first_text = Some(Instant::now());
    }

    /// The first clause of `chars` characters went to the speech queue.
    pub(crate) fn first_clause_queued(&mut self, chars: usize) {
        self.first_clause_queued = Some((Instant::now(), chars));
    }

    /// The engine returned its first audio, with whether it came from the cache.
    pub(crate) fn tts_first_audio(&mut self, cache_hit: bool, adapter: &'static str) {
        self.tts_first_audio = Some((Instant::now(), cache_hit, adapter));
    }

    /// Records how long the voice stayed silent between two sentences' audio,
    /// keeping the longest such gap.
    pub(crate) fn tts_sentence_gap(&mut self, gap: Duration) {
        self.tts_sentence_gap_max = Some(match self.tts_sentence_gap_max {
            Some(longest) => longest.max(gap),
            None => gap,
        });
    }

    /// Records that playback found the device had nothing left to play.
    pub(crate) fn tts_underrun(&mut self) {
        self.tts_underruns = self.tts_underruns.saturating_add(1);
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
            quick_reply_first_text_ms = self.since(self.quick_reply_first_text),
            head_first_text_ms = self.since(self.head_first_text),
            first_clause_ms = self.since(self.first_clause_queued.map(|(at, _)| at)),
            first_clause_chars = self.first_clause_queued.map(|(_, chars)| chars),
            tts_first_audio_ms = self.since(self.tts_first_audio.map(|(at, ..)| at)),
            tts_cache_hit = self.tts_first_audio.map(|(_, hit, _)| hit),
            tts_adapter = self.tts_first_audio.map(|(_, _, adapter)| adapter),
            tts_sentence_gap_max_ms = self.tts_sentence_gap_max.map(millis),
            tts_underruns = self.tts_underruns,
            batch_only = self.batch_only,
            turn_detect_ms = self.turn_detect_ms,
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
            quick_reply_first_text: Some(start + Duration::from_millis(300)),
            head_first_text: Some(start + Duration::from_millis(700)),
            first_clause_queued: Some((start + Duration::from_millis(820), 12)),
            tts_first_audio: Some((start + Duration::from_millis(910), false, "voicevox")),
            tts_sentence_gap_max: Some(Duration::from_millis(90)),
            tts_underruns: 3,
            batch_only: false,
            turn_detect_ms: Some(14),
        };
        assert_eq!(trace.since(trace.stream_started), Some(20));
        assert_eq!(trace.since(trace.commit_received), Some(400));
        assert_eq!(trace.since(trace.stt_done.map(|(at, ..)| at)), Some(520));
        assert_eq!(
            trace.since(trace.tts_first_audio.map(|(at, ..)| at)),
            Some(910)
        );
        assert_eq!(trace.since(trace.quick_reply_first_text), Some(300));
        assert_eq!(trace.since(trace.head_first_text), Some(700));
        assert_eq!(trace.first_clause_queued.map(|(_, chars)| chars), Some(12));
        assert_eq!(
            trace.tts_first_audio.map(|(_, _, adapter)| adapter),
            Some("voicevox")
        );
        assert!(!trace.batch_only);
        assert_eq!(trace.turn_detect_ms, Some(14));
        assert_eq!(trace.tts_sentence_gap_max, Some(Duration::from_millis(90)));
        assert_eq!(trace.tts_underruns, 3);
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
            trace.since(trace.quick_reply_first_text),
            trace.since(trace.head_first_text),
            trace.since(trace.first_clause_queued.map(|(at, _)| at)),
            trace.since(trace.tts_first_audio.map(|(at, ..)| at)),
        ];
        assert!(milestones.iter().all(Option::is_none));
        assert!(!trace.batch_only, "an ordinary turn is not batch-only");
        assert_eq!(trace.turn_detect_ms, None);
        assert_eq!(trace.tts_sentence_gap_max, None, "no gap was observed");
        assert_eq!(trace.tts_underruns, 0, "playback never ran dry");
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
        trace.quick_reply_first_text();
        trace.head_first_text();
        trace.first_clause_queued(24);
        trace.tts_first_audio(true, "voicevox");
        trace.tts_sentence_gap(Duration::from_millis(35));
        trace.tts_underrun();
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
            trace.since(trace.quick_reply_first_text),
            trace.since(trace.head_first_text),
            trace.since(trace.first_clause_queued.map(|(at, _)| at)),
            trace.since(trace.tts_first_audio.map(|(at, ..)| at)),
        ];
        assert!(milestones.iter().all(Option::is_some), "{milestones:?}");
        assert_eq!(trace.tts_sentence_gap_max, Some(Duration::from_millis(35)));
        assert_eq!(trace.tts_underruns, 1);
        trace.emit();
    }

    #[test]
    fn the_longest_sentence_gap_and_every_underrun_are_kept() {
        let mut trace = TurnTrace::new();
        trace.tts_sentence_gap(Duration::from_millis(120));
        trace.tts_sentence_gap(Duration::from_millis(40));
        trace.tts_sentence_gap(Duration::from_millis(85));
        assert_eq!(
            trace.tts_sentence_gap_max,
            Some(Duration::from_millis(120)),
            "only the longest gap is reported"
        );
        assert_eq!(trace.tts_underruns, 0);
        for _ in 0..4 {
            trace.tts_underrun();
        }
        assert_eq!(trace.tts_underruns, 4);
        trace.emit();
    }

    #[test]
    fn a_batch_only_turn_records_the_detector_that_ended_it() {
        let mut trace = TurnTrace::new();
        assert!(!trace.batch_only);
        assert_eq!(trace.turn_detect_ms, None);
        trace.set_turn_detect_ms(0);
        assert_eq!(
            trace.turn_detect_ms, None,
            "a detector that reports no time is no milestone"
        );
        trace.set_batch_only(true);
        trace.set_turn_detect_ms(14);
        assert!(trace.batch_only);
        assert_eq!(trace.turn_detect_ms, Some(14));
        // A batch-only turn still reports, with its flag and detector time.
        trace.emit();
    }
}
