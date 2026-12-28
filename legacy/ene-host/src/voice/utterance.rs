//! One utterance: the sentences one companion says, and the floor they hold.
//!
//! The actor hands the [`Floor`] over, and the job that speaks an utterance ends
//! on its own once the floor is gone.

use super::{
    AudioPacket, Preparing, SpeechSetup, WIRE_RATE,
    latency::{Milestone, TurnClock},
    speaker::{Samples, Speaker},
};
use crate::{
    actor::{Actor, Host, id},
    error::invalid,
};
use anyhow::{Context as _, Result, ensure};
use ene_rpc::{
    self as w,
    audio_output::Event,
    pcm::{encode, fade_in, fade_out},
};
use futures_util::StreamExt as _;
use std::{
    pin::pin,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time::sleep};
use tokio_util::sync::CancellationToken;

/// How many sentences may be handed to playback, which is how far the engine
/// may run ahead of the device.
const HANDOFF_DEPTH: usize = 3;
/// The bytes of one audio packet: about 85 ms at 24 kHz, 16-bit mono.
const PACKET_BYTES: usize = 4096;
/// How far ahead of playback the device is fed before this side waits.
const LEAD: Duration = Duration::from_millis(1500);
/// The length of a sentence-boundary ramp: 5 ms at the wire rate.
const RAMP: usize = (WIRE_RATE as usize / 1000) * 5;

/// Which companion may speak, and over what.
///
/// One utterance is audible at a time, so losing the floor and being cancelled
/// are the same event: an utterance publishes exactly while its own token is not
/// cancelled, and a newer one replaces the floor it takes.
pub(crate) struct Floor {
    pub companion: String,
    pub utterance: String,
    /// Cancelled once the utterance is over, whether it was cut short or said
    /// to its end.
    pub cancel: CancellationToken,
}

/// One sentence on its way from the engine to the device.
struct Sentence {
    /// The text it shows, or empty for an engine that speaks the whole utterance
    /// as one.
    caption: String,
    samples: mpsc::UnboundedReceiver<Result<Vec<f32>>>,
}

/// Starts one utterance and its queue of sentences.
///
/// `speaker` is the engine being prepared for it, which the utterance awaits
/// itself, and `clock` follows the turn from the moment the speaker finished.
/// Answers `None` when nobody can hear the companion.
pub(crate) async fn open(
    actor: &mut Actor,
    companion: &str,
    speaker: Preparing,
    clock: TurnClock,
) -> Result<Option<mpsc::UnboundedSender<String>>> {
    let Some(active) = actor.activations.get(companion) else {
        return Ok(None);
    };
    if actor.host.audio.receiver_count() == 0
        || !actor.devices.contains_key(active.device_id.as_str())
    {
        return Ok(None);
    }
    let device_id = active.device_id.clone();
    // A companion only speaks while it holds the floor, so taking it from
    // whoever holds it now also stops that utterance's playback.
    if let Some(floor) = &actor.floor {
        let held = floor.companion.clone();
        stop_speech(actor, &held);
    }
    let cancel = actor.host.shutdown.child_token();
    let utterance_id = id();
    actor.floor = Some(Floor {
        companion: companion.to_owned(),
        utterance: utterance_id.clone(),
        cancel: cancel.clone(),
    });
    let utterance = Utterance {
        host: actor.host.clone(),
        device_id,
        companion_id: companion.to_owned(),
        utterance_id,
        clock,
        cancel,
    };
    let (queue, sentences) = mpsc::unbounded_channel();
    actor.jobs.spawn(spoken(utterance, speaker, sentences));
    Ok(Some(queue))
}

/// Says one piece of text, which the caller has already judged worth saying.
pub(crate) async fn speak(actor: &mut Actor, request: w::SpeakRequest) -> Result<w::Empty> {
    if request.text.trim().is_empty() || request.text.len() > 4096 {
        return Err(invalid("invalid speech text"));
    }
    if !say(actor, &request.companion_id, request.text).await? {
        return Err(invalid(
            "speech requires an active device and a synthesis model",
        ));
    }
    Ok(w::Empty::default())
}

/// Says `text` for a companion, reading what it needs to speak and preparing
/// its engine first. Answers whether anybody heard it.
pub(crate) async fn say(actor: &mut Actor, companion: &str, text: String) -> Result<bool> {
    let Some(setup) = SpeechSetup::read(actor, companion).await? else {
        return Ok(false);
    };
    let speaker = setup.prepare(&actor.host);
    let Some(utterance) = open(actor, companion, speaker, TurnClock::default()).await? else {
        return Ok(false);
    };
    Ok(utterance.send(text).is_ok())
}

/// Stops whatever this companion is saying, and tells its device to stop too.
pub(crate) fn stop_speech(actor: &mut Actor, companion: &str) {
    let held = actor.floor.take_if(|floor| floor.companion == companion);
    let utterance = held.as_ref().map(|floor| floor.utterance.clone());
    if let Some(floor) = held {
        floor.cancel.cancel();
    }
    if let Some(active) = actor.activations.get(companion) {
        let _no_receivers = actor.host.audio.send(AudioPacket {
            device_id: active.device_id.clone(),
            output: w::AudioOutput {
                companion_id: companion.into(),
                utterance_id: utterance.unwrap_or_default(),
                event: Some(Event::Stop(Box::default())),
                ..Default::default()
            },
        });
    }
}

/// Stops every companion on `device`. A device plays what it was sent for a
/// moment after the utterance has left the host, so this does not ask who still
/// holds the floor.
pub(crate) fn silence(actor: &mut Actor, device: &str) {
    let present: Vec<String> = actor.on_device(device).map(str::to_owned).collect();
    for companion in present {
        stop_speech(actor, &companion);
    }
}

/// Whether a companion on `device` is speaking or still preparing its reply.
pub(crate) fn busy_on(actor: &Actor, device: &str) -> bool {
    let here = |companion: &str| actor.on_device(device).any(|present| present == companion);
    let mut turns = actor.conversations.turns.iter();
    actor
        .floor
        .as_ref()
        .is_some_and(|floor| here(&floor.companion))
        || turns.any(|(companion, turn)| {
            !turn.dialogue.cancel.is_cancelled() && here(companion.as_str())
        })
}

/// One utterance: the device it plays on, the floor it holds, and the turn it
/// times.
struct Utterance {
    host: Host,
    device_id: String,
    companion_id: String,
    utterance_id: String,
    cancel: CancellationToken,
    /// The turn this utterance speaks for, which its milestones are counted in.
    clock: TurnClock,
}

impl Utterance {
    /// Tells the device what happens next, while this utterance holds the floor:
    /// losing it and being cancelled are the same event.
    fn send(&self, event: Event) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        let packet = AudioPacket {
            device_id: self.device_id.clone(),
            output: w::AudioOutput {
                utterance_id: self.utterance_id.clone(),
                companion_id: self.companion_id.clone(),
                event: Some(event),
                ..Default::default()
            },
        };
        self.host.audio.send(packet).is_ok()
    }

    /// Waits until nobody is talking on this utterance's device, so a voice
    /// starts only once the speaker is done.
    async fn wait_for_speaker(&self) -> Result<()> {
        let mut open = self.host.listening.subscribe();
        open.wait_for(|open| !open.contains_key(&self.device_id))
            .await?;
        Ok(())
    }
}

/// Speaks one utterance, tells the device how it ended, and gives up the floor.
async fn spoken(
    utterance: Utterance,
    speaker: Preparing,
    sentences: mpsc::UnboundedReceiver<String>,
) {
    let performed = utterance
        .cancel
        .run_until_cancelled(async {
            let speaker = speaker.await.context("the speaker could not be prepared")?;
            perform(&utterance, &speaker, sentences).await
        })
        .await;
    match performed {
        Some(Ok(true)) => {
            let _sent = utterance.send(Event::End(Box::default()));
        }
        Some(Err(error)) => {
            tracing::debug!(%error, "the utterance ended early");
            let _sent = utterance.send(Event::Stop(Box::default()));
        }
        // Nothing was heard, or whoever took the floor told the device.
        Some(Ok(false)) | None => {}
    }
    utterance.clock.reached(Milestone::Finished);
    let Utterance {
        host, utterance_id, ..
    } = utterance;
    let _stopped = host
        .call(async move |actor| {
            // Whoever took the floor since keeps it.
            let floor = &mut actor.floor;
            if let Some(over) = floor.take_if(|floor| floor.utterance == utterance_id) {
                over.cancel.cancel();
            }
            Ok(())
        })
        .await;
}

/// Speaks the queued sentences through one engine, and answers whether the
/// device was sent anything to play.
///
/// The engine runs beside playback, a few sentences ahead of it. Playback ends
/// the utterance: either it has played everything, or it met what went wrong.
async fn perform(
    utterance: &Utterance,
    speaker: &Speaker,
    sentences: mpsc::UnboundedReceiver<String>,
) -> Result<bool> {
    let (handoff, synthesized) = mpsc::channel(HANDOFF_DEPTH);
    let mut playing = pin!(play(utterance, synthesized));
    tokio::select! {
        played = &mut playing => return played,
        () = synthesize(speaker, sentences, handoff) => {}
    }
    playing.await
}

/// Reads the queued sentences from the engine, as fast as it answers: one at a time,
/// or all as one from an engine that is told them as they are written. What goes
/// wrong with a sentence is played in its place.
async fn synthesize(
    speaker: &Speaker,
    mut sentences: mpsc::UnboundedReceiver<String>,
    handoff: mpsc::Sender<Sentence>,
) {
    let begin = async |caption: String| {
        let (sounds, samples) = mpsc::unbounded_channel();
        let begun = handoff.send(Sentence { caption, samples }).await;
        begun.is_ok().then_some(sounds)
    };
    if speaker.converses() {
        if let Some(sounds) = begin(String::new()).await {
            forward(speaker.converse(sentences), sounds).await;
        }
        return;
    }
    while let Some(text) = sentences.recv().await {
        let Some(sounds) = begin(text.clone()).await else {
            break;
        };
        forward(speaker.say(&text), sounds).await;
    }
}

/// Passes one sentence on to playback, up to its end or its first failure.
async fn forward(mut audio: Samples<'_>, sounds: mpsc::UnboundedSender<Result<Vec<f32>>>) {
    while let Some(samples) = audio.next().await {
        let failed = samples.is_err();
        if sounds.send(samples).is_err() || failed {
            break;
        }
    }
}

/// Plays the sentences in the order they were queued, and answers whether there
/// was anything to play.
async fn play(utterance: &Utterance, mut sentences: mpsc::Receiver<Sentence>) -> Result<bool> {
    let mut pacing = Pacing::new(utterance);
    let mut shaper = Shaper::default();
    while let Some(mut sentence) = sentences.recv().await {
        pacing.caption = sentence.caption;
        while let Some(samples) = sentence.samples.recv().await {
            pacing.push(&shaper.push(&samples?)).await?;
        }
        pacing.push(&shaper.finish()).await?;
    }
    Ok(pacing.origin.is_some())
}

/// Joins the sentences of one utterance without a click: a sentence fades out at
/// its end, and the one after it fades in.
///
/// The end of a sentence is only known once it is there, so its last samples are
/// always held back.
#[derive(Default)]
struct Shaper {
    held: Vec<f32>,
    /// Whether the current sentence follows another and has not faded in yet.
    fading_in: bool,
}

impl Shaper {
    /// Takes the next samples of the sentence, and answers what can play.
    fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        self.held.extend_from_slice(samples);
        let playable = self.held.len().saturating_sub(RAMP);
        if playable > 0 && std::mem::take(&mut self.fading_in) {
            fade_in(&mut self.held, RAMP);
        }
        self.held.drain(..playable).collect()
    }

    /// Ends the sentence, and answers the last of it.
    fn finish(&mut self) -> Vec<f32> {
        self.fading_in = true;
        let mut end = std::mem::take(&mut self.held);
        fade_out(&mut end, RAMP);
        end
    }
}

/// Paces one utterance's packets into the device.
struct Pacing<'a> {
    utterance: &'a Utterance,
    /// When the first packet left, which every later wait is measured from.
    origin: Option<Instant>,
    /// How much audio has been sent since.
    sent: Duration,
    /// Whether the device had already run dry at the previous packet, so a run
    /// of late packets counts as the one underrun it is.
    behind: bool,
    /// What the next packet shows: the sentence it starts, or nothing.
    caption: String,
}

impl<'a> Pacing<'a> {
    fn new(utterance: &'a Utterance) -> Self {
        Self {
            utterance,
            origin: None,
            sent: Duration::ZERO,
            behind: false,
            caption: String::new(),
        }
    }

    /// Sends `samples` in packets, never further ahead of playback than the
    /// device needs.
    async fn push(&mut self, samples: &[f32]) -> Result<()> {
        let clock = self.utterance.clock;
        for packet in encode(samples).chunks(PACKET_BYTES) {
            let origin = match self.origin {
                Some(origin) => origin,
                None => {
                    self.utterance.wait_for_speaker().await?;
                    clock.reached(Milestone::FirstAudio);
                    *self.origin.insert(Instant::now())
                }
            };
            self.sent += audio_duration(packet.len());
            let elapsed = origin.elapsed();
            let behind = elapsed >= self.sent;
            if behind && !self.behind {
                clock.reached(Milestone::Underrun);
            }
            self.behind = behind;
            sleep(self.sent.saturating_sub(elapsed + LEAD)).await;
            let chunk = w::AudioChunk {
                pcm: packet.to_vec(),
                caption: std::mem::take(&mut self.caption),
                ..Default::default()
            };
            let sent = self.utterance.send(chunk.into());
            ensure!(sent, "the utterance lost its device");
        }
        Ok(())
    }
}

/// How long `bytes` of 16-bit mono audio at the wire rate plays for.
fn audio_duration(bytes: usize) -> Duration {
    Duration::from_secs_f64(bytes as f64 / f64::from(WIRE_RATE) / 2.0)
}
