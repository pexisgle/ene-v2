//! The microphone: the thread that opens it, cleans what it hears and has the
//! gate cut it into utterances.

use super::{
    Hearing, Hold, Judge, Mode, Score, VoiceEvent, VoiceStatus, ends_stream, gate::Gate, rms,
    whole_blocks,
};
use crate::preferences::Preferences;
use anyhow::{Context as _, Result};
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use ene_rpc::pcm::{VOICE_RATE, WIRE_RATE};
use sonora::{
    AudioProcessing, Config, StreamConfig,
    config::{EchoCanceller, HighPassFilter},
};
use std::{
    any::Any,
    io,
    sync::mpsc::{self, Receiver, Sender},
    thread,
};
use tokio::sync::{mpsc::UnboundedSender, watch};

/// What the gate hears, and what the speaker plays.
const VOICE: StreamConfig = StreamConfig::new(VOICE_RATE, 1);
const PLAYED: StreamConfig = StreamConfig::new(WIRE_RATE, 1);
/// What the canceller leaves of a voice that was only an echo, at most. Even that
/// sounds like speech until it knows the room.
const ECHO: f32 = 0.3;
/// How long the room may still answer to what the speaker played, in blocks.
const REVERBERATION: u32 = 50;
/// A level move smaller than this is not worth a repaint.
const LEVEL_STEP: u32 = 2;

/// The microphone, as the rest of the desktop reaches it.
#[derive(Clone)]
pub(crate) struct Ears {
    inputs: Sender<Input>,
    status: watch::Receiver<VoiceStatus>,
}

/// What happens to the ears, one after another.
pub(super) enum Input {
    Mode(Mode),
    Press(Hold),
    /// Lets go of the microphone and sends what it heard.
    Release(Hold),
    /// Lets go of the microphone and forgets what it heard.
    Cancel(Hold),
    /// What the microphone picked up, as one channel.
    Heard {
        rate: u32,
        samples: Vec<f32>,
    },
    /// What the speaker played, which the microphone picks up as well.
    Played(Vec<f32>),
    /// The microphone is gone.
    Lost(String),
    /// What tells whether a pause ends an utterance, unless it is missing.
    Judge(Option<Score>),
}

impl Ears {
    /// Starts the thread, which reports to `events`. The status it leads to is
    /// read from `status`.
    pub(crate) fn listen(
        preferences: watch::Receiver<Preferences>,
        events: UnboundedSender<VoiceEvent>,
        status: watch::Receiver<VoiceStatus>,
    ) -> io::Result<Self> {
        let (inputs, happened) = mpsc::channel();
        let detector = earshot::Detector::default_boxed();
        let listener = Listener::new(open, inputs.clone(), detect(detector), preferences, events);
        thread::Builder::new()
            .name("ene-ears".into())
            .spawn(move || listener.run(&happened))?;
        Ok(Self { inputs, status })
    }

    /// Ears without a thread, and what they are told.
    #[cfg(test)]
    pub(super) fn untold() -> (Self, Receiver<Input>) {
        let (inputs, told) = mpsc::channel();
        let status = watch::channel(VoiceStatus::default()).1;
        (Self { inputs, status }, told)
    }

    /// Ears that never hear anything.
    #[cfg(test)]
    pub(crate) fn deaf() -> Self {
        Self::untold().0
    }

    pub(crate) fn status(&self) -> watch::Receiver<VoiceStatus> {
        self.status.clone()
    }

    pub(crate) fn now(&self) -> watch::Ref<'_, VoiceStatus> {
        self.status.borrow()
    }

    pub(crate) fn mode(&self) -> Mode {
        self.now().hearing.mode
    }

    /// Whether the person holds the microphone open for `hold`.
    pub(crate) fn holds(&self, hold: Hold) -> bool {
        self.now().hearing.held == Some(hold)
    }

    pub(crate) fn set_mode(&self, mode: Mode) {
        self.tell(Input::Mode(mode));
    }

    pub(crate) fn press(&self, hold: Hold) {
        self.tell(Input::Press(hold));
    }

    pub(crate) fn release(&self, hold: Hold) {
        self.tell(Input::Release(hold));
    }

    pub(crate) fn cancel(&self, hold: Hold) {
        self.tell(Input::Cancel(hold));
    }

    pub(super) fn tell(&self, input: Input) {
        // The thread only ends with the desktop.
        let _ended = self.inputs.send(input);
    }
}

fn detect(mut detector: Box<earshot::Detector>) -> Score {
    Box::new(move |frame| detector.predict(frame).as_f32())
}

/// A microphone that is open for as long as this is kept.
type Microphone = Box<dyn Any + Send>;

/// The thread that listens.
struct Listener {
    open: fn(&Sender<Input>) -> Result<Microphone>,
    /// Where an open microphone puts what it picks up.
    inputs: Sender<Input>,
    preferences: watch::Receiver<Preferences>,
    events: UnboundedSender<VoiceEvent>,
    microphone: Option<Microphone>,
    /// Takes the rumble and the speaker's echo out of a voice, 10 ms at a time.
    cleaner: AudioProcessing,
    /// What does not fill 10 ms yet.
    heard: Vec<f32>,
    played: Vec<f32>,
    /// How many more blocks may hold an echo.
    echoes: u32,
    gate: Gate,
    /// What was reported last.
    hearing: Hearing,
}

impl Listener {
    fn new(
        open: fn(&Sender<Input>) -> Result<Microphone>,
        inputs: Sender<Input>,
        detector: Score,
        preferences: watch::Receiver<Preferences>,
        events: UnboundedSender<VoiceEvent>,
    ) -> Self {
        let cleaner = AudioProcessing::builder().config(Config {
            high_pass_filter: Some(HighPassFilter::default()),
            echo_canceller: Some(EchoCanceller::default()),
            ..Config::default()
        });
        Self {
            open,
            inputs,
            preferences,
            microphone: None,
            cleaner: cleaner.build(),
            heard: Vec::new(),
            played: Vec::new(),
            echoes: 0,
            gate: Gate::new(detector, events.clone()),
            events,
            hearing: Hearing::default(),
        }
    }

    fn run(mut self, inputs: &Receiver<Input>) {
        for input in inputs {
            self.take(input);
        }
    }

    fn take(&mut self, input: Input) {
        let mut now = self.hearing.clone();
        match input {
            Input::Mode(mode) => now.mode = mode,
            Input::Press(hold) => {
                now.held = Some(hold);
                self.gate.hold(hold);
            }
            Input::Release(hold) if now.held == Some(hold) => {
                now.held = None;
                self.gate.release();
            }
            Input::Cancel(hold) if now.held == Some(hold) => {
                now.held = None;
                self.gate.cancel();
            }
            Input::Heard { rate, samples } if self.microphone.is_some() => {
                now.level = (rms(&samples).min(1.0) * 100.0).round() as u32;
                self.hear(rate, &samples);
            }
            Input::Played(samples) if self.microphone.is_some() => self.hear_speaker(&samples),
            Input::Lost(reason) if self.microphone.is_some() => give_up(&mut now, reason),
            Input::Judge(judge) => {
                now.judge = if judge.is_some() {
                    Judge::Model
                } else {
                    Judge::Silence
                };
                self.gate.judge = judge;
            }
            // It arrived too late to matter.
            Input::Release(_)
            | Input::Cancel(_)
            | Input::Heard { .. }
            | Input::Played(_)
            | Input::Lost(_) => {}
        }
        if now.listens() && self.microphone.is_none() {
            match (self.open)(&self.inputs) {
                Ok(microphone) => {
                    self.microphone = Some(microphone);
                    now.failure = None;
                }
                Err(error) => give_up(&mut now, format!("{error:#}")),
            }
        }
        // Closed while nobody listens, so the system does not show it in use.
        if !now.listens() {
            self.microphone = None;
            self.gate.cancel();
            now.level = 0;
        }
        now.speech = self.gate.open();
        self.report(now);
    }

    fn hear(&mut self, rate: u32, samples: &[f32]) {
        let from = StreamConfig::new(rate, 1);
        let detection = self.preferences.borrow().detection;
        for block in
            whole_blocks(&mut self.heard, samples, from.num_frames()).chunks(from.num_frames())
        {
            self.echoes = self.echoes.saturating_sub(1);
            let mut voice = vec![0.0; VOICE.num_frames()];
            match self.cleaner.process_capture_f32_with_config(
                &[block],
                &from,
                &VOICE,
                &mut [&mut voice],
            ) {
                Ok(()) => {
                    if self.echoes > 0 && rms(&voice) < ECHO * rms(block) {
                        voice.fill(0.0);
                    }
                    self.gate.push(&voice, detection);
                }
                Err(error) => tracing::warn!(?error, "a moment of the microphone was lost"),
            }
        }
    }

    /// Learns what the microphone picks up without anybody speaking.
    fn hear_speaker(&mut self, samples: &[f32]) {
        for block in
            whole_blocks(&mut self.played, samples, PLAYED.num_frames()).chunks(PLAYED.num_frames())
        {
            if rms(block) > 0.0 {
                self.echoes = REVERBERATION;
            }
            let mut unused = vec![0.0; PLAYED.num_frames()];
            if let Err(error) = self.cleaner.process_render_f32_with_config(
                &[block],
                &PLAYED,
                &PLAYED,
                &mut [&mut unused],
            ) {
                tracing::warn!(?error, "a moment of the speaker was not heard");
            }
        }
    }

    /// Tells the desktop once something moved visibly.
    fn report(&mut self, now: Hearing) {
        let last = Hearing {
            level: now.level,
            ..self.hearing.clone()
        };
        if last != now || now.level.abs_diff(self.hearing.level) >= LEVEL_STEP {
            self.hearing = now.clone();
            // Nobody listens any more once the desktop is closing.
            let _closed = self.events.send(VoiceEvent::Hearing(now));
        }
    }
}

/// Lets go of everything, so the next use opens the microphone that is there by
/// then.
fn give_up(now: &mut Hearing, reason: String) {
    now.mode = Mode::PushToTalk;
    now.held = None;
    now.failure = Some(reason);
}

/// Opens the default microphone, whose callback only mixes its channels.
fn open(inputs: &Sender<Input>) -> Result<Microphone> {
    let device = cpal::default_host()
        .default_input_device()
        .context("マイクが見つかりません")?;
    let config = device.default_input_config()?.config();
    let (rate, channels) = (config.sample_rate, usize::from(config.channels));
    let (heard, lost) = (inputs.clone(), inputs.clone());
    let stream = device.build_input_stream(
        config,
        move |samples: &[f32], _| {
            let samples = mix(samples, channels);
            let _ended = heard.send(Input::Heard { rate, samples });
        },
        move |error| {
            tracing::warn!(%error, "the microphone reported an error");
            if ends_stream(&error) {
                let _ended = lost.send(Input::Lost(error.to_string()));
            }
        },
        None,
    )?;
    stream.play()?;
    Ok(Box::new(stream))
}

/// Averages the channels. What a driver delivers as no number is silence.
fn mix(samples: &[f32], channels: usize) -> Vec<f32> {
    let average = |frame: &[f32]| frame.iter().sum::<f32>() / channels as f32;
    let number = |sample: f32| if sample.is_finite() { sample } else { 0.0 };
    samples.chunks(channels).map(average).map(number).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::Segment;
    use anyhow::bail;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const RATE: u32 = 48_000;

    /// Ears that hear what a test plays to them.
    struct Bench {
        listener: Listener,
        events: UnboundedReceiver<VoiceEvent>,
    }

    impl Bench {
        fn new() -> Self {
            Self::with(|_| Ok(Box::new(())))
        }

        fn with(open: fn(&Sender<Input>) -> Result<Microphone>) -> Self {
            let (heard, events) = unbounded_channel();
            let preferences = watch::channel(Preferences::default()).1;
            let detector = Box::new(|frame: &[f32]| f32::from(rms(frame) > 0.01));
            let inputs = mpsc::channel().0;
            Self {
                listener: Listener::new(open, inputs, detector, preferences, heard),
                events,
            }
        }

        /// Takes one input, and returns what the ears then do.
        fn take(&mut self, input: Input) -> &Hearing {
            self.listener.take(input);
            &self.listener.hearing
        }

        fn hear(&mut self, samples: &[f32]) -> &Hearing {
            let samples = samples.to_vec();
            self.take(Input::Heard {
                rate: RATE,
                samples,
            })
        }

        fn uses_the_microphone(&self) -> bool {
            self.listener.microphone.is_some()
        }

        fn segments(&mut self) -> Vec<Segment> {
            std::iter::from_fn(|| self.events.try_recv().ok())
                .filter_map(|event| match event {
                    VoiceEvent::Segment(Segment::Chunk { .. }) | VoiceEvent::Hearing(_) => None,
                    VoiceEvent::Segment(segment) => Some(segment),
                })
                .collect()
        }
    }

    /// A noise at `rate`, the same at every rate.
    fn noise(rate: u32, millis: u32) -> Vec<f32> {
        let at = |index: u32| f64::from(index) / f64::from(rate) * std::f64::consts::TAU;
        let tones = [210.0, 390.0, 730.0, 1_270.0, 2_110.0, 3_370.0];
        (0..rate / 1_000 * millis)
            .map(|index| {
                tones
                    .iter()
                    .map(|tone| (at(index) * tone).sin())
                    .sum::<f64>()
            })
            .map(|sum| sum as f32 / 12.0)
            .collect()
    }

    #[test]
    fn the_microphone_is_open_only_while_somebody_listens() {
        let mut bench = Bench::new();
        for (input, open) in [
            (Input::Mode(Mode::Automatic), true),
            (Input::Mode(Mode::Muted), false),
            (Input::Press(Hold::Talk), true),
            // Another button does not let go of it.
            (Input::Release(Hold::Test), true),
            (Input::Release(Hold::Talk), false),
            (Input::Press(Hold::Test), true),
            (Input::Cancel(Hold::Test), false),
            (Input::Mode(Mode::Automatic), true),
            (Input::Mode(Mode::PushToTalk), false),
        ] {
            assert_eq!(bench.take(input).listens(), open);
            assert_eq!(bench.uses_the_microphone(), open);
        }
    }

    #[test]
    fn a_microphone_that_cannot_open_gives_its_reason() {
        let mut bench = Bench::with(|_| bail!("unplugged"));
        let now = bench.take(Input::Mode(Mode::Automatic));
        assert_eq!(now.failure.as_deref(), Some("unplugged"));
        assert_eq!(now.mode, Mode::PushToTalk);
    }

    #[test]
    fn a_microphone_that_is_lost_ends_what_it_recorded() {
        let mut bench = Bench::new();
        bench.take(Input::Press(Hold::Talk));
        assert!(bench.hear(&noise(RATE, 100)).speech);
        let now = bench.take(Input::Lost("unplugged".into()));
        assert_eq!(now.failure.as_deref(), Some("unplugged"));
        assert!(!now.speech && now.level == 0 && now.held.is_none());
        let held = Some(Hold::Talk);
        assert_eq!(bench.segments(), [Segment::Start { held }, Segment::Cancel]);
        // The next use opens the one that is there by then.
        assert_eq!(bench.take(Input::Press(Hold::Talk)).failure, None);
    }

    #[test]
    fn muting_forgets_what_was_being_said() {
        let mut bench = Bench::new();
        bench.take(Input::Mode(Mode::Automatic));
        assert!(bench.hear(&noise(RATE, 500)).speech);
        bench.take(Input::Mode(Mode::Muted));
        let start = Segment::Start { held: None };
        assert_eq!(bench.segments(), [start, Segment::Cancel]);
    }

    #[test]
    fn a_companion_does_not_hear_itself() {
        let mut bench = Bench::new();
        bench.take(Input::Mode(Mode::Automatic));
        let (played, mut heard) = (noise(WIRE_RATE, 3_000), noise(RATE, 3_000));
        for sample in &mut heard {
            *sample *= 0.5;
        }
        for (played, heard) in played.chunks(240).zip(heard.chunks(480)) {
            bench.take(Input::Played(played.to_vec()));
            bench.hear(heard);
        }
        assert_eq!(bench.segments(), []);
        // The same sound without the speaker is somebody in the room.
        for heard in heard.chunks(480) {
            bench.take(Input::Played(vec![0.0; 240]));
            bench.hear(heard);
        }
        assert_eq!(bench.segments(), [Segment::Start { held: None }]);
    }

    #[test]
    fn channels_are_averaged_and_no_number_is_silence() {
        let samples = [0.2, 0.6, f32::NAN, 0.1, 1.0, -1.0];
        assert_eq!(mix(&samples, 2), [0.4, 0.0, 0.0]);
    }
}
