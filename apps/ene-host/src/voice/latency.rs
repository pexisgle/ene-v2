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
    pass_started: Option<Instant>,
    commit_received: Option<Instant>,
    stt_done: Option<(Instant, bool)>,
    retrieve_done: Option<(Instant, bool)>,
    /// Whether the turn opened with the quick reply its draft wrote.
    draft_used: Option<bool>,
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
            pass_started: None,
            commit_received: None,
            stt_done: None,
            retrieve_done: None,
            draft_used: None,
            quick_reply_first_text: None,
            head_first_text: None,
            first_clause_queued: None,
            tts_first_audio: None,
            tts_sentence_gap_max: None,
            tts_underruns: 0,
        }
    }

    /// Capture began: the first sample of the turn is on its way.
    pub(crate) fn stream_started(&mut self) {
        self.stream_started = Some(Instant::now());
    }

    /// The speaker paused, so a pass began transcribing before they finished.
    pub(crate) fn pass_started(&mut self) {
        self.pass_started = Some(Instant::now());
    }

    /// The speaker finished, so the final transcript can be made.
    pub(crate) fn commit_received(&mut self) {
        self.commit_received = Some(Instant::now());
    }

    /// The final transcript arrived, with whether a pass at a pause had already
    /// produced it.
    pub(crate) fn stt_done(&mut self, reused: bool) {
        self.stt_done = Some((Instant::now(), reused));
    }

    /// Recall finished, with whether its answer came from the draft.
    pub(crate) fn retrieve_done(&mut self, drafted: bool) {
        self.retrieve_done = Some((Instant::now(), drafted));
    }

    /// The turn started, with whether a draft had already written its quick
    /// reply.
    pub(crate) fn draft_used(&mut self, used: bool) {
        self.draft_used = Some(used);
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

    /// Milliseconds from the end of the speaker's utterance to the first audio
    /// they heard back: the wait the listener notices.
    fn voice_after_end(&self) -> Option<u64> {
        let (voice, ..) = self.tts_first_audio?;
        Some(millis(voice.checked_duration_since(self.commit_received?)?))
    }

    /// Writes the turn's timings as one structured log line.
    pub(crate) fn emit(&self) {
        tracing::info!(
            target: "ene_voice_latency",
            stream_ms = self.since(self.stream_started),
            pass_ms = self.since(self.pass_started),
            commit_ms = self.since(self.commit_received),
            stt_ms = self.since(self.stt_done.map(|(at, _)| at)),
            stt_reused = self.stt_done.map(|(_, hit)| hit),
            retrieve_ms = self.since(self.retrieve_done.map(|(at, _)| at)),
            retrieve_drafted = self.retrieve_done.map(|(_, hit)| hit),
            draft_used = self.draft_used,
            quick_reply_first_text_ms = self.since(self.quick_reply_first_text),
            head_first_text_ms = self.since(self.head_first_text),
            first_clause_ms = self.since(self.first_clause_queued.map(|(at, _)| at)),
            first_clause_chars = self.first_clause_queued.map(|(_, chars)| chars),
            tts_first_audio_ms = self.since(self.tts_first_audio.map(|(at, ..)| at)),
            tts_cache_hit = self.tts_first_audio.map(|(_, hit, _)| hit),
            tts_adapter = self.tts_first_audio.map(|(_, _, adapter)| adapter),
            tts_sentence_gap_max_ms = self.tts_sentence_gap_max.map(millis),
            tts_underruns = self.tts_underruns,
            voice_after_end_ms = self.voice_after_end(),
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
            pass_started: Some(start + Duration::from_millis(30)),
            commit_received: Some(start + Duration::from_millis(400)),
            stt_done: Some((start + Duration::from_millis(520), true)),
            retrieve_done: Some((start + Duration::from_millis(540), true)),
            draft_used: Some(true),
            quick_reply_first_text: Some(start + Duration::from_millis(300)),
            head_first_text: Some(start + Duration::from_millis(700)),
            first_clause_queued: Some((start + Duration::from_millis(820), 12)),
            tts_first_audio: Some((start + Duration::from_millis(910), false, "voicevox")),
            tts_sentence_gap_max: Some(Duration::from_millis(90)),
            tts_underruns: 3,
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
        assert_eq!(trace.tts_sentence_gap_max, Some(Duration::from_millis(90)));
        assert_eq!(trace.tts_underruns, 3);
        assert_eq!(trace.voice_after_end(), Some(510));
    }

    #[test]
    fn a_milestone_that_never_came_reports_nothing() {
        let trace = TurnTrace::started_at(Instant::now());
        let milestones = [
            trace.since(trace.stream_started),
            trace.since(trace.pass_started),
            trace.since(trace.commit_received),
            trace.since(trace.stt_done.map(|(at, ..)| at)),
            trace.since(trace.retrieve_done.map(|(at, _)| at)),
            trace.since(trace.quick_reply_first_text),
            trace.since(trace.head_first_text),
            trace.since(trace.first_clause_queued.map(|(at, _)| at)),
            trace.since(trace.tts_first_audio.map(|(at, ..)| at)),
        ];
        assert!(milestones.iter().all(Option::is_none));
        assert_eq!(trace.voice_after_end(), None);
        assert_eq!(trace.tts_sentence_gap_max, None, "no gap was observed");
        assert_eq!(trace.tts_underruns, 0, "playback never ran dry");
        // An untouched turn still reports, with nothing but its own duration.
        trace.emit();
    }

    #[test]
    fn a_recorded_turn_reports_the_milestones_it_reached() {
        let mut trace = TurnTrace::new();
        trace.stream_started();
        trace.pass_started();
        trace.commit_received();
        trace.stt_done(true);
        trace.retrieve_done(false);
        trace.draft_used(false);
        trace.quick_reply_first_text();
        trace.head_first_text();
        trace.first_clause_queued(24);
        trace.tts_first_audio(true, "voicevox");
        trace.tts_sentence_gap(Duration::from_millis(35));
        trace.tts_underrun();
        assert_eq!(trace.stt_done.map(|(_, hit)| hit), Some(true));
        assert_eq!(trace.tts_first_audio.map(|(_, hit, _)| hit), Some(true));
        let milestones = [
            trace.since(trace.stream_started),
            trace.since(trace.pass_started),
            trace.since(trace.commit_received),
            trace.since(trace.stt_done.map(|(at, ..)| at)),
            trace.since(trace.retrieve_done.map(|(at, _)| at)),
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
}
