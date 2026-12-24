//! Cuts what the microphone hears into utterances.
//!
//! A detector scores every frame. Enough speech in a row opens an utterance, and
//! a pause ends it: soon when the judge finds that the speaker is done, late when
//! it does not.

use super::{Hold, Score, Segment, VoiceEvent, turn, whole_blocks};
use ene_rpc::pcm::{VOICE_RATE, encode};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tokio::sync::mpsc::UnboundedSender;

/// The samples the detector scores at once: 16 ms.
const FRAME: usize = 256;
/// How much of the previous score a frame keeps, as in `earshot`'s own segmenter.
const SMOOTHING: f32 = 0.4;
/// The speech in a row that opens an utterance.
const ONSET: u32 = frames(80);
/// The samples kept from before that, so the first word is not clipped.
const PRE_ROLL: usize = frames(80 + 256) as usize * FRAME;
/// An utterance with less speech than this is a cough, not a message.
const SHORTEST: u32 = frames(144);
/// A monologue ends at its first short pause after 25 s, and after 30 s wherever
/// it is.
const LONG: u32 = frames(25_000);
const SHORT_PAUSE: u32 = frames(208);
const LONGEST: u32 = frames(30_000);
/// How much longer a pause lasts until it is judged again.
const RECHECK: u32 = frames(256);

const fn frames(millis: u32) -> u32 {
    millis * VOICE_RATE / 1_000 / FRAME as u32
}

/// How speech is told apart on this desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Detection {
    pub sensitivity: Sensitivity,
    pub pause: Pause,
}

/// How eagerly an utterance is opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Sensitivity {
    Low,
    #[default]
    Normal,
    High,
}

impl Sensitivity {
    /// The score that starts speech, and the one that keeps it going.
    const fn scores(self) -> (f32, f32) {
        match self {
            Self::Low => (0.65, 0.42),
            Self::Normal => (0.52, 0.34),
            Self::High => (0.40, 0.26),
        }
    }
}

/// How long a pause keeps an utterance open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Pause {
    Short,
    #[default]
    Normal,
    Long,
}

/// What ends an utterance.
struct Ending {
    /// The silence that is a pause, which the host hears of and the judge is
    /// asked about.
    pause: u32,
    /// How sure the judge must be that the speaker is done.
    done: f32,
    /// The silence that ends it whatever the judge says.
    longest: u32,
    /// The silence that ends it without a judge.
    unjudged: u32,
}

impl Pause {
    const fn ending(self) -> Ending {
        match self {
            Self::Short => Ending {
                pause: frames(224),
                done: 0.42,
                longest: frames(1_400),
                unjudged: frames(448),
            },
            Self::Normal => Ending {
                pause: frames(288),
                done: 0.50,
                longest: frames(2_000),
                unjudged: frames(640),
            },
            Self::Long => Ending {
                pause: frames(384),
                done: 0.62,
                longest: frames(3_000),
                unjudged: frames(992),
            },
        }
    }
}

enum State {
    /// Nothing is said, except for this many frames of speech in a row.
    Quiet(u32),
    Speaking(Utterance),
    /// The person records by hand, and the detector has no say.
    Held,
}

/// What was said so far, in frames.
#[derive(Default)]
struct Utterance {
    length: u32,
    voiced: u32,
    /// The silence since the last speech.
    silence: u32,
    /// The samples since the host heard of a pause. They are sent if the speaker
    /// goes on; otherwise the host uses what it recognized by then.
    withheld: Vec<f32>,
}

pub(super) struct Gate {
    events: UnboundedSender<VoiceEvent>,
    /// How much a frame sounds like speech.
    detector: Score,
    /// How much an utterance sounds complete. It takes a moment to tell, and what
    /// is heard meanwhile waits.
    pub(super) judge: Option<Score>,
    state: State,
    /// The smoothed score of the latest frame.
    score: f32,
    /// The samples that do not fill a frame yet.
    rest: Vec<f32>,
    /// The latest samples: those before an utterance, then the utterance itself.
    recent: VecDeque<f32>,
}

impl Gate {
    pub(super) fn new(detector: Score, events: UnboundedSender<VoiceEvent>) -> Self {
        Self {
            events,
            detector,
            judge: None,
            state: State::Quiet(0),
            score: 0.0,
            rest: Vec::new(),
            recent: VecDeque::new(),
        }
    }

    /// Whether an utterance is open.
    pub(super) fn open(&self) -> bool {
        !matches!(self.state, State::Quiet(_))
    }

    /// Records whatever is said from now on.
    pub(super) fn hold(&mut self, hold: Hold) {
        self.cancel();
        self.tell(Segment::Start { held: Some(hold) });
        self.state = State::Held;
    }

    /// Ends what was recorded by hand.
    pub(super) fn release(&mut self) {
        self.close(Segment::Commit);
    }

    /// Drops the open utterance and everything heard before.
    pub(super) fn cancel(&mut self) {
        self.close(Segment::Cancel);
    }

    fn close(&mut self, end: Segment) {
        if self.open() {
            self.tell(end);
        }
        self.state = State::Quiet(0);
        self.score = 0.0;
        self.rest.clear();
        self.recent.clear();
    }

    pub(super) fn push(&mut self, samples: &[f32], detection: Detection) {
        for frame in whole_blocks(&mut self.rest, samples, FRAME).chunks(FRAME) {
            self.frame(frame, detection);
        }
    }

    fn frame(&mut self, frame: &[f32], detection: Detection) {
        self.score = SMOOTHING * self.score + (1.0 - SMOOTHING) * (self.detector)(frame);
        self.recent.extend(frame);
        let (start, stay) = detection.sensitivity.scores();
        self.state = match std::mem::replace(&mut self.state, State::Quiet(0)) {
            State::Held => {
                self.send(frame);
                State::Held
            }
            State::Speaking(utterance) => {
                self.keep(turn::WINDOW);
                self.speaking(utterance, frame, self.score >= stay, detection.pause)
            }
            State::Quiet(voiced) => {
                self.keep(PRE_ROLL);
                match voiced + 1 {
                    _ if self.score < start => State::Quiet(0),
                    ONSET => self.begin(),
                    voiced => State::Quiet(voiced),
                }
            }
        };
    }

    /// Opens an utterance with everything heard since just before its onset.
    fn begin(&self) -> State {
        self.tell(Segment::Start { held: None });
        let heard = Vec::from_iter(self.recent.iter().copied());
        self.send(&heard);
        State::Speaking(Utterance {
            length: ONSET,
            voiced: ONSET,
            ..Utterance::default()
        })
    }

    fn speaking(
        &mut self,
        mut utterance: Utterance,
        frame: &[f32],
        voiced: bool,
        pause: Pause,
    ) -> State {
        let ending = pause.ending();
        utterance.length += 1;
        utterance.voiced += u32::from(voiced);
        utterance.silence = if voiced { 0 } else { utterance.silence + 1 };
        utterance.withheld.extend_from_slice(frame);
        if utterance.silence <= ending.pause {
            self.send(&std::mem::take(&mut utterance.withheld));
        }
        let Utterance {
            length, silence, ..
        } = utterance;
        let message = utterance.voiced >= SHORTEST;
        if message && silence == ending.pause {
            self.tell(Segment::Pause);
        }
        let done = match &mut self.judge {
            Some(judge) if message => {
                let since = silence.checked_sub(ending.pause);
                silence >= ending.longest
                    || since.is_some_and(|since| since.is_multiple_of(RECHECK))
                        && judge(self.recent.make_contiguous()) >= ending.done
            }
            _ => silence >= ending.unjudged,
        };
        if !done && length < LONGEST && (length < LONG || silence < SHORT_PAUSE) {
            return State::Speaking(utterance);
        }
        self.tell(if message {
            Segment::Commit
        } else {
            Segment::Cancel
        });
        // What was sent is not sent again with the next utterance.
        self.keep(silence as usize * FRAME);
        State::Quiet(0)
    }

    /// Forgets all but the latest `most` samples.
    fn keep(&mut self, most: usize) {
        let excess = self.recent.len().saturating_sub(most);
        self.recent.drain(..excess);
    }

    fn send(&self, samples: &[f32]) {
        self.tell(Segment::Chunk {
            pcm: encode(samples),
        });
    }

    fn tell(&self, segment: Segment) {
        // Nobody listens any more once the desktop is closing.
        let _closed = self.events.send(VoiceEvent::Segment(segment));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_rpc::pcm::decode;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    /// A gate whose detector hears speech in every sample that is not zero.
    struct Bench {
        gate: Gate,
        events: UnboundedReceiver<VoiceEvent>,
        detection: Detection,
    }

    impl Bench {
        fn new() -> Self {
            let (heard, events) = unbounded_channel();
            Self {
                gate: Gate::new(Box::new(|frame| frame[0]), heard),
                events,
                detection: Detection::default(),
            }
        }

        /// Has a judge answer `scores` one after another, and returns how many
        /// samples it was asked about each time.
        fn judge(&mut self, scores: &'static [f32]) -> Arc<Mutex<Vec<usize>>> {
            let asked = Arc::new(Mutex::new(Vec::new()));
            let (noted, mut scores) = (asked.clone(), scores.iter());
            self.gate.judge = Some(Box::new(move |turn| {
                noted.lock().push(turn.len());
                *scores.next().expect("another answer")
            }));
            asked
        }

        /// Hears this many milliseconds of a voice, then of silence, and so on.
        fn hear(&mut self, millis: &[u32]) -> Vec<Step> {
            for (index, millis) in millis.iter().enumerate() {
                let sample = if index % 2 == 0 { 0.99 } else { 0.0 };
                self.push(sample, *millis);
            }
            self.steps()
        }

        fn push(&mut self, sample: f32, millis: u32) {
            let samples = vec![sample; samples(millis)];
            // As the microphone delivers it.
            for block in samples.chunks(160) {
                self.gate.push(block, self.detection);
            }
        }

        /// What was told since the last time, with the audio in one piece.
        fn steps(&mut self) -> Vec<Step> {
            let mut steps = Vec::new();
            while let Ok(VoiceEvent::Segment(segment)) = self.events.try_recv() {
                match (segment, steps.last_mut()) {
                    (Segment::Chunk { pcm }, Some(Step::Audio(audio))) => {
                        audio.extend(decode(&pcm))
                    }
                    (Segment::Chunk { pcm }, _) => steps.push(Step::Audio(decode(&pcm))),
                    (Segment::Start { held }, _) => steps.push(Step::Start(held)),
                    (Segment::Pause, _) => steps.push(Step::Pause),
                    (Segment::Commit, _) => steps.push(Step::Commit),
                    (Segment::Cancel, _) => steps.push(Step::Cancel),
                }
            }
            steps
        }
    }

    #[derive(Debug, PartialEq)]
    enum Step {
        Start(Option<Hold>),
        Audio(Vec<f32>),
        Pause,
        Commit,
        Cancel,
    }

    fn samples(millis: u32) -> usize {
        (millis * VOICE_RATE / 1_000) as usize
    }

    /// How many samples were sent, and how many of them hold a voice.
    fn sent(steps: &[Step]) -> (usize, usize) {
        let audio = steps.iter().filter_map(|step| match step {
            Step::Audio(audio) => Some(audio),
            _ => None,
        });
        let audio: Vec<f32> = audio.flatten().copied().collect();
        (
            audio.len(),
            audio.iter().filter(|sample| **sample > 0.5).count(),
        )
    }

    /// The steps without their audio.
    fn outline(steps: Vec<Step>) -> Vec<Step> {
        steps
            .into_iter()
            .filter(|step| !matches!(step, Step::Audio(_)))
            .collect()
    }

    #[test]
    fn a_sentence_is_sent_whole_with_the_moment_before_it() {
        let mut bench = Bench::new();
        bench.push(0.0, 512);
        let steps = bench.hear(&[1_024, 1_024]);
        let Some(Step::Audio(audio)) = steps.get(1) else {
            panic!("no audio: {steps:?}");
        };
        assert!(audio[..samples(256)].iter().all(|sample| *sample == 0.0));
        assert!(audio[samples(256)] > 0.5);
        assert_eq!(sent(&steps).1, samples(1_024));
        let start = Step::Start(None);
        assert_eq!(outline(steps), [start, Step::Pause, Step::Commit]);
    }

    #[test]
    fn a_click_is_not_heard_and_a_cough_is_forgotten() {
        let mut bench = Bench::new();
        assert_eq!(bench.hear(&[48, 1_008]), []);
        let steps = bench.hear(&[112, 1_008]);
        assert_eq!(outline(steps), [Step::Start(None), Step::Cancel]);
    }

    #[test]
    fn what_follows_a_pause_is_only_sent_if_the_speaker_goes_on() {
        let mut bench = Bench::new();
        let steps = bench.hear(&[512, 496, 512, 1_008]);
        let (all, voice) = sent(&steps);
        assert_eq!(voice, samples(1_024));
        // The first pause as a whole, and the second one until it was told.
        assert!((samples(1_024 + 496 + 288)..samples(1_024 + 496 + 320)).contains(&all));
        let outline = outline(steps);
        assert_eq!(
            outline,
            [Step::Start(None), Step::Pause, Step::Pause, Step::Commit]
        );
    }

    #[test]
    fn the_judge_ends_a_turn_at_once_or_is_asked_again() {
        let mut bench = Bench::new();
        let asked = bench.judge(&[0.9]);
        let steps = bench.hear(&[512, 336]);
        assert_eq!(
            outline(steps),
            [Step::Start(None), Step::Pause, Step::Commit]
        );
        assert_eq!(asked.lock().len(), 1);

        let asked = bench.judge(&[0.1, 0.1, 0.9]);
        let steps = bench.hear(&[512, 800]);
        assert_eq!(outline(steps), [Step::Start(None), Step::Pause]);
        let steps = bench.hear(&[0, 64]);
        assert_eq!(outline(steps), [Step::Commit]);
        // Each time about the whole turn, and nothing that came before it.
        let asked = asked.lock().clone();
        assert!(asked[0] > samples(512) && asked.is_sorted());
        assert!(asked[2] < samples(336 + 512 + 864));
    }

    #[test]
    fn a_long_silence_ends_a_turn_that_the_judge_finds_unfinished() {
        let mut bench = Bench::new();
        bench.judge(&[0.0; 7]);
        assert_eq!(
            outline(bench.hear(&[512, 1_984])),
            [Step::Start(None), Step::Pause]
        );
        assert_eq!(outline(bench.hear(&[0, 64])), [Step::Commit]);
        // It never hears a cough.
        bench.judge(&[]);
        assert_eq!(
            outline(bench.hear(&[112, 1_008])),
            [Step::Start(None), Step::Cancel]
        );
    }

    #[test]
    fn a_monologue_is_cut_at_a_short_pause_or_after_half_a_minute() {
        let mut bench = Bench::new();
        bench.judge(&[]);
        let steps = bench.hear(&[24_000, 240, 2_000, 240]);
        assert_eq!(outline(steps), [Step::Start(None), Step::Commit]);

        let mut bench = Bench::new();
        let steps = bench.hear(&[40_000]);
        // Nothing is lost at the cut, and nothing is sent twice.
        assert_eq!(sent(&steps).1, samples(40_000));
        let start = || Step::Start(None);
        assert_eq!(outline(steps), [start(), Step::Commit, start()]);
    }

    #[test]
    fn the_person_decides_what_a_held_microphone_records() {
        let mut bench = Bench::new();
        bench.hear(&[512]);
        bench.gate.hold(Hold::Talk);
        let steps = bench.hear(&[0, 4_000, 512]);
        assert_eq!(sent(&steps).0, samples(4_512));
        let started = Step::Start(Some(Hold::Talk));
        assert_eq!(outline(steps), [Step::Cancel, started]);
        bench.gate.release();
        assert_eq!(bench.steps(), [Step::Commit]);
        bench.gate.hold(Hold::Test);
        bench.gate.cancel();
        bench.gate.release();
        assert_eq!(bench.steps(), [Step::Start(Some(Hold::Test)), Step::Cancel]);
    }

    #[test]
    fn the_person_chooses_how_eagerly_and_how_patiently_it_listens() {
        for (sensitivity, opens) in [
            (Sensitivity::Low, false),
            (Sensitivity::Normal, false),
            (Sensitivity::High, true),
        ] {
            let mut bench = Bench::new();
            bench.detection.sensitivity = sensitivity;
            bench.push(0.45, 512);
            assert_eq!(bench.gate.open(), opens, "{sensitivity:?}");
        }
        for (pause, open) in [
            (Pause::Short, false),
            (Pause::Normal, true),
            (Pause::Long, true),
        ] {
            let mut bench = Bench::new();
            bench.detection.pause = pause;
            bench.hear(&[512, 560]);
            assert_eq!(bench.gate.open(), open, "{pause:?}");
        }
    }
}
