//! The speaker: one reply at a time on the default output device.

use super::{Ears, ears::Input, ends_stream, rms};
use anyhow::{Context as _, Result};
use cpal::{
    BufferSize, StreamConfig,
    traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _},
};
use ene_rpc::{
    AudioOutput,
    audio_output::Event,
    pcm::{WIRE_RATE, decode},
};
use parking_lot::Mutex;
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::watch;

/// The audio as the host sends it. The system converts it to what the device
/// runs at.
const FORMAT: StreamConfig = StreamConfig {
    channels: 1,
    sample_rate: WIRE_RATE,
    buffer_size: BufferSize::Default,
};
/// How much audio must wait before a reply starts, or goes on after it ran dry.
///
/// An engine slower than real time delivers each packet just after the one before
/// it played out. Going on with every packet would be heard as crackling; waiting
/// for a lead turns that into a rare pause between words.
const LEAD: usize = millis(250) as usize;
/// How fast the sound comes and goes around a silence, with every sample. A step
/// in the waveform is heard as a click.
const ATTACK: f32 = 1.0 / millis(5);
const RELEASE: f32 = 1.0 / millis(3);
/// How loud a reply stays while the person speaks over it, and how fast it gets
/// there.
const DUCKED: f32 = 0.25;
const DUCKING: f32 = 1.0 / millis(12);
/// How far the mouth opens for a level.
const LIP_GAIN: f32 = 5.0;

/// How many samples last this long.
const fn millis(millis: u16) -> f32 {
    WIRE_RATE as f32 * millis as f32 / 1_000.0
}

/// What is heard from the speaker right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Heard {
    /// Whose reply it is, empty when there is none.
    pub companion: String,
    /// The sentence that is read aloud.
    pub caption: String,
}

/// The speaker, as the rest of the desktop reaches it.
#[derive(Clone)]
pub(crate) struct Speaker {
    playing: Arc<Mutex<Playing>>,
    /// The open device, which plays for as long as this is kept.
    stream: Arc<Mutex<Option<cpal::Stream>>>,
    heard: watch::Receiver<Heard>,
}

impl Speaker {
    /// A speaker whose echo the `ears` know. It opens with the first reply.
    pub(crate) fn new(ears: Ears) -> Self {
        let (shown, heard) = watch::channel(Heard::default());
        Self {
            playing: Arc::new(Mutex::new(Playing::new(ears, shown))),
            stream: Arc::default(),
            heard,
        }
    }

    /// What of a reply is being heard.
    pub(crate) fn heard(&self) -> watch::Receiver<Heard> {
        self.heard.clone()
    }

    /// How far `companion` opens its mouth now, from 0 to 1.
    pub(crate) fn lip(&self, companion: &str) -> f32 {
        let playing = self.playing.lock();
        let speaks = playing
            .reply
            .as_ref()
            .is_some_and(|reply| reply.companion == companion);
        if speaks { playing.lip } else { 0.0 }
    }

    /// Lowers the reply while the person speaks, or brings it back.
    pub(crate) fn duck(&self, on: bool) {
        self.playing.lock().ducked = on;
    }

    /// Drops the reply, heard or not, together with what still comes of it.
    pub(crate) fn interrupt(&self) {
        self.playing.lock().interrupt();
    }

    /// Plays the next step of a reply.
    pub(crate) fn take(&self, output: AudioOutput) -> Result<()> {
        if !self.playing.lock().take(output) {
            return Ok(());
        }
        let opened = self.warm();
        if opened.is_err() {
            self.interrupt();
        }
        opened
    }

    /// Opens the device unless it is open, so a reply plays at once.
    pub(crate) fn warm(&self) -> Result<()> {
        let mut stream = self.stream.lock();
        if stream.is_none() || std::mem::take(&mut self.playing.lock().lost) {
            *stream = None;
            *stream = Some(self.open()?);
        }
        Ok(())
    }

    /// Has `companion` say something, with its mouth open this far.
    #[cfg(test)]
    pub(crate) fn says(&self, companion: &str, lip: f32) {
        let mut playing = self.playing.lock();
        playing.take(AudioOutput {
            companion_id: companion.into(),
            event: Some(ene_rpc::AudioChunk::default().into()),
            ..AudioOutput::default()
        });
        playing.lip = lip;
    }

    fn open(&self) -> Result<cpal::Stream> {
        let device = cpal::default_host()
            .default_output_device()
            .context("no output device")?;
        let (playing, lost) = (self.playing.clone(), self.playing.clone());
        // The lock is only ever held to move samples, far shorter than a buffer.
        let stream = device.build_output_stream(
            FORMAT,
            move |buffer: &mut [f32], _| playing.lock().render(buffer),
            move |error| {
                tracing::warn!(%error, "the speaker reported an error");
                if ends_stream(&error) {
                    lost.lock().lose();
                }
            },
            None,
        )?;
        stream.play()?;
        Ok(stream)
    }
}

/// A reply that waits or plays.
struct Reply {
    companion: String,
    utterance: String,
    samples: VecDeque<f32>,
    played: usize,
    /// The sentences that were not heard yet, by the sample each starts at.
    captions: VecDeque<(usize, String)>,
    caption: String,
    /// Nothing more follows, so there is no lead to wait for.
    ended: bool,
    /// Whether it has the lead it needs.
    flowing: bool,
}

impl Reply {
    fn next(&mut self) -> Option<f32> {
        if self.ended || self.samples.len() >= LEAD {
            self.flowing = true;
        }
        let sample = self.flowing.then(|| self.samples.pop_front()).flatten();
        self.flowing = sample.is_some();
        self.played += usize::from(self.flowing);
        sample
    }

    fn finished(&self) -> bool {
        self.ended && self.samples.is_empty()
    }
}

/// What the device plays.
struct Playing {
    reply: Option<Reply>,
    /// The reply that was stopped last. What still comes of it is ignored.
    stopped: Option<String>,
    ducked: bool,
    volume: f32,
    /// The last sample of a reply, which a silence fades out from.
    last: f32,
    /// How far the sound is faded in, from 0 to 1.
    fade: f32,
    lip: f32,
    /// The device is gone.
    lost: bool,
    heard: watch::Sender<Heard>,
    ears: Ears,
}

impl Playing {
    fn new(ears: Ears, heard: watch::Sender<Heard>) -> Self {
        Self {
            reply: None,
            stopped: None,
            ducked: false,
            volume: 1.0,
            last: 0.0,
            fade: 0.0,
            lip: 0.0,
            lost: false,
            heard,
            ears,
        }
    }

    /// Takes the next step of a reply, and answers whether there is more to play.
    fn take(&mut self, output: AudioOutput) -> bool {
        let AudioOutput {
            companion_id,
            utterance_id,
            event,
            ..
        } = output;
        let Some(event) = event else { return false };
        let same = |reply: &Reply| reply.utterance == utterance_id;
        if let Event::Stop(_) = event {
            // One that names no utterance stops whatever the companion says.
            let any = |reply: &Reply| utterance_id.is_empty() && reply.companion == companion_id;
            if self
                .reply
                .as_ref()
                .is_some_and(|reply| same(reply) || any(reply))
            {
                self.interrupt();
            } else if !utterance_id.is_empty() {
                // It may come before the first sample.
                self.stopped = Some(utterance_id);
            }
            return false;
        }
        if self.stopped.as_ref() == Some(&utterance_id) {
            return false;
        }
        if !self.reply.as_ref().is_some_and(same) {
            self.interrupt();
        }
        let reply = self.reply.get_or_insert_with(|| Reply {
            companion: companion_id,
            utterance: utterance_id,
            samples: VecDeque::new(),
            played: 0,
            captions: VecDeque::new(),
            caption: String::new(),
            ended: false,
            flowing: false,
        });
        match event {
            Event::Audio(chunk) => {
                // The host captions the first chunk of every sentence.
                if !chunk.caption.is_empty() {
                    let start = reply.played + reply.samples.len();
                    reply.captions.push_back((start, chunk.caption));
                }
                reply.samples.extend(decode(&chunk.pcm));
            }
            Event::End(_) => reply.ended = true,
            Event::Stop(_) => {}
        }
        self.show();
        true
    }

    fn interrupt(&mut self) {
        if let Some(reply) = self.reply.take() {
            self.stopped = Some(reply.utterance);
            self.show();
        }
    }

    /// The next packet opens the device that is the default by then. A reply that
    /// gets none is over.
    fn lose(&mut self) {
        self.lost = true;
        self.reply.take_if(|reply| reply.ended);
        self.show();
    }

    /// Fills what the device plays next.
    fn render(&mut self, buffer: &mut [f32]) {
        let volume = if self.ducked { DUCKED } else { 1.0 };
        for sample in &mut *buffer {
            self.volume += (volume - self.volume).clamp(-DUCKING, DUCKING);
            *sample = self.next() * self.volume;
        }
        self.lip = (rms(buffer) * LIP_GAIN).min(1.0);
        // The silences count too, so the ears hear the time that the room heard.
        self.ears.tell(Input::Played(buffer.to_vec()));
        self.reply.take_if(|reply| reply.finished());
        self.show();
    }

    /// The next sample of the reply, or of the fade into and out of a silence.
    fn next(&mut self) -> f32 {
        let step = match self.reply.as_mut().and_then(Reply::next) {
            Some(sample) => {
                self.last = sample;
                ATTACK
            }
            None => -RELEASE,
        };
        self.fade = (self.fade + step).clamp(0.0, 1.0);
        self.last * self.fade
    }

    /// Tells the desktop whose voice is heard, and which sentence.
    fn show(&mut self) {
        let (mut companion, mut caption) = ("", "");
        if let Some(reply) = &mut self.reply {
            let played = reply.played;
            while let Some((_, begun)) = reply.captions.pop_front_if(|(start, _)| *start <= played)
            {
                reply.caption = begun;
            }
            (companion, caption) = (&reply.companion, &reply.caption);
        }
        self.heard.send_if_modified(|heard| {
            let changed = heard.companion != companion || heard.caption != caption;
            if changed {
                companion.clone_into(&mut heard.companion);
                caption.clone_into(&mut heard.caption);
            }
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_rpc::{AudioChunk, pcm::encode};
    use std::{f32::consts::TAU, sync::mpsc::Receiver};

    /// A device that plays only when a test asks it to.
    struct Device {
        playing: Playing,
        heard: watch::Receiver<Heard>,
        echo: Receiver<Input>,
    }

    impl Device {
        fn new() -> Self {
            let (ears, echo) = Ears::untold();
            let (shown, heard) = watch::channel(Heard::default());
            Self {
                playing: Playing::new(ears, shown),
                heard,
                echo,
            }
        }

        /// Sends a step of `utterance`, which `companion` says.
        fn send(&mut self, companion: &str, utterance: &str, event: impl Into<Event>) -> bool {
            self.playing.take(AudioOutput {
                companion_id: companion.into(),
                utterance_id: utterance.into(),
                event: Some(event.into()),
                ..AudioOutput::default()
            })
        }

        /// Sends a step of the only reply that a test has.
        fn say(&mut self, event: impl Into<Event>) {
            assert!(self.send("ene", "u", event));
        }

        /// Plays the next `time` milliseconds.
        fn play(&mut self, time: u16) -> Vec<f32> {
            let mut buffer = vec![0.0; millis(time) as usize];
            self.playing.render(&mut buffer);
            buffer
        }

        fn heard(&self) -> (String, String) {
            let heard = self.heard.borrow().clone();
            (heard.companion, heard.caption)
        }
    }

    /// `time` milliseconds of a 100 Hz tone, slow enough that a click stands out
    /// from it, as the first chunk of a sentence unless `caption` is empty.
    fn sentence(caption: &str, time: u16) -> AudioChunk {
        let turn = TAU * 100.0 / f32::from(WIRE_RATE as u16);
        let samples: Vec<f32> = (0..millis(time) as u16)
            .map(|index| (turn * f32::from(index)).sin() * 0.5)
            .collect();
        AudioChunk {
            pcm: encode(&samples),
            caption: caption.into(),
            ..AudioChunk::default()
        }
    }

    fn tone(time: u16) -> AudioChunk {
        sentence("", time)
    }

    fn end() -> Event {
        Event::End(Box::default())
    }

    fn stop() -> Event {
        Event::Stop(Box::default())
    }

    fn peak(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0, |peak, sample| peak.max(sample.abs()))
    }

    #[test]
    fn a_reply_waits_for_a_lead_and_is_heard_to_its_last_sample() {
        let mut device = Device::new();
        device.say(tone(200));
        assert_eq!(peak(&device.play(100)), 0.0, "200 ms are no lead yet");
        device.say(tone(200));
        assert!(peak(&device.play(300)) > 0.4);
        // It ran dry after another 100 ms, and needs a lead again.
        device.play(200);
        device.say(tone(100));
        assert_eq!(peak(&device.play(50)), 0.0, "one late packet is no lead");
        // The end needs none.
        device.say(end());
        assert!(peak(&device.play(99)) > 0.4);
        assert_eq!(device.heard().0, "ene");
        device.play(2);
        assert_eq!(device.heard().0, "");
    }

    #[test]
    fn a_pause_never_clicks_and_a_steady_reply_is_left_alone() {
        let mut device = Device::new();
        let mut heard = Vec::new();
        for _ in 0..2 {
            device.say(tone(330));
            heard.extend(device.play(400));
        }
        let largest = heard.windows(2).map(|pair| (pair[1] - pair[0]).abs());
        assert!(largest.fold(0.0, f32::max) < 0.05);
        let steady = millis(10) as usize..millis(320) as usize;
        assert_eq!(heard[steady.clone()], decode(&tone(330).pcm)[steady]);
    }

    #[test]
    fn a_reply_steps_back_while_the_person_speaks() {
        let mut device = Device::new();
        device.say(tone(1_000));
        assert!(peak(&device.play(100)) > 0.4);
        device.playing.ducked = true;
        device.play(20);
        assert!((0.1..0.15).contains(&peak(&device.play(100))));
        device.playing.ducked = false;
        device.play(20);
        assert!(peak(&device.play(100)) > 0.4);
    }

    #[test]
    fn a_caption_shows_from_the_first_sample_of_its_sentence() {
        let mut device = Device::new();
        for caption in ["", "最初の文。", "次の文。"] {
            device.say(sentence(caption, 200));
        }
        for (time, caption) in [
            (199, ""),
            (1, "最初の文。"),
            (199, "最初の文。"),
            (1, "次の文。"),
        ] {
            device.play(time);
            assert_eq!(device.heard(), ("ene".into(), caption.into()));
        }
    }

    #[test]
    fn a_stop_reaches_the_utterance_or_the_companion_it_names() {
        for (companion, utterance, stops) in [
            ("ene", "u", true),
            ("ene", "", true),
            ("ene", "another", false),
            ("mei", "", false),
        ] {
            let mut device = Device::new();
            device.say(tone(500));
            device.send(companion, utterance, stop());
            assert_eq!(device.heard().0.is_empty(), stops);
            device.play(10);
            assert_eq!(peak(&device.play(100)) == 0.0, stops);
        }
    }

    #[test]
    fn what_still_comes_of_a_stopped_reply_leaves_the_next_one_alone() {
        let mut device = Device::new();
        device.say(sentence("一つ目。", 500));
        device.send("mei", "v", sentence("二つ目。", 500));
        assert!(!device.send("ene", "u", tone(500)));
        assert!(!device.send("ene", "u", end()));
        device.play(1);
        assert_eq!(device.heard(), ("mei".into(), "二つ目。".into()));
        // A stop may come before the first sample.
        device.send("ene", "w", stop());
        assert!(!device.send("ene", "w", tone(500)));
        assert_eq!(device.heard().0, "mei");
    }

    #[test]
    fn a_lost_device_ends_the_reply_that_gets_no_more() {
        let mut device = Device::new();
        device.say(tone(500));
        device.playing.lose();
        assert_eq!(device.heard().0, "ene", "the next packet opens another one");
        device.say(end());
        device.playing.lose();
        assert_eq!(device.heard().0, "");
    }

    #[test]
    fn the_mouth_moves_only_for_the_companion_that_speaks() {
        let speaker = Speaker::new(Ears::deaf());
        assert!(speaker.playing.lock().take(AudioOutput {
            companion_id: "ene".into(),
            event: Some(tone(500).into()),
            ..AudioOutput::default()
        }));
        speaker.playing.lock().render(&mut [0.0; 480]);
        assert!(speaker.lip("ene") > 0.5);
        assert_eq!(speaker.lip("mei"), 0.0);
        speaker.interrupt();
        assert_eq!(speaker.lip("ene"), 0.0);
    }

    #[test]
    fn the_ears_hear_every_sample_the_room_does() {
        let mut device = Device::new();
        device.say(tone(300));
        for time in [100, 250] {
            let room = device.play(time);
            let Ok(Input::Played(echo)) = device.echo.try_recv() else {
                panic!("the ears heard nothing");
            };
            assert_eq!(echo, room);
        }
    }
}
