//! One input stream: the audio as it arrives, and what a pause already heard.
//!
//! Every pause transcribes the audio so far while the speaker may still go on,
//! so the end usually finds its transcript waiting. A pass always reads the
//! whole buffer and new audio drops it, so one field says all there is to say
//! about what the utterance has heard.

use super::latency::{Milestone, TurnClock};
use super::{RATES, SpeechSetup, TRANSCRIPTION_RATE, utterance};
use crate::{
    actor::{Actor, Host},
    chat::Draft,
    error::{ApiError, denied, invalid},
    model::{Assignment, Model},
    store,
};
use anyhow::{Context as _, Result};
use connectrpc::ErrorCode;
use ene_core::utterance::{is_actionable_transcript, is_backchannel};
use ene_rpc::{self as w, audio_input::Event, model_selection::Role};
use futures_util::{Stream, StreamExt as _, future::BoxFuture, stream::BoxStream};
use std::{collections::HashMap, time::Duration};
use tokio::sync::watch;

/// The most audio one input stream may buffer, in bytes.
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
/// Speech that runs this long stops the companion before it is transcribed.
const INTERRUPT_AFTER: Duration = Duration::from_secs(1);

/// What the client sends on one input stream.
pub(crate) type Events = BoxStream<'static, Result<Event>>;

/// Follows one input stream from its `start` to its `end`, and answers the
/// transcripts its client should see: what each pause heard, then the final one.
///
/// A stream that closes without its `end` is dropped unheard.
pub(crate) fn listen(
    host: Host,
    mut events: Events,
) -> impl Stream<Item = Result<w::Transcription>> + Send {
    async_stream::try_stream! {
        let Some(first) = events.next().await else { return };
        let mut listener = Listener::start(host, first?).await?;
        while let Some(transcription) = listener.next(&mut events).await? {
            let is_final = transcription.is_final;
            yield transcription;
            if is_final { break; }
        }
    }
}

/// One utterance's listening state: the device it is spoken on, the engine that
/// reads it, and what it has heard so far.
struct Listener {
    host: Host,
    device: String,
    /// The rate the speaker's audio is captured at.
    rate: u32,
    model: Model,
    /// The companions on the device, which are the ones that may answer.
    companions: Vec<w::Companion>,
    buffer: Vec<u8>,
    pass: Option<Pass>,
    /// Whether this utterance already stopped the companion that was speaking.
    interrupted: bool,
    /// Holds back a voice that has not started on this device while the
    /// speaker talks.
    _listening: Listening,
}

/// The transcript of the audio as it stood at the last pause.
enum Pass {
    /// The engine is still reading the audio. Dropping this stops it.
    Running(Reading),
    /// What the engine heard, and the draft of the reply to it.
    Heard { text: String, draft: Option<Draft> },
}

type Reading = BoxFuture<'static, Result<String>>;

impl Listener {
    /// Binds one input stream to its device, and resolves what reads it. The
    /// stream's first event says where the audio comes from.
    async fn start(host: Host, first: Event) -> Result<Self> {
        let Event::Start(start) = first else {
            return Err(invalid("audio start required"));
        };
        if !RATES.contains(&start.sample_rate) {
            return Err(invalid("invalid sample rate"));
        }
        let device = start.device_id;
        let (model, companions) = resolve(&host, device.clone()).await?;
        let mut listener = Self {
            _listening: Listening::start(&host, device.clone()),
            host,
            device,
            rate: start.sample_rate,
            model,
            companions,
            buffer: Vec::new(),
            pass: None,
            interrupted: false,
        };
        if start.push_to_talk {
            listener.interrupt().await?;
        }
        Ok(listener)
    }

    /// The next transcript the client should see, or `None` once it hangs up.
    async fn next(&mut self, events: &mut Events) -> Result<Option<w::Transcription>> {
        loop {
            tokio::select! {
                event = events.next() => match event.transpose()? {
                    Some(Event::Pcm(pcm)) => self.audio(&pcm).await?,
                    Some(Event::Pause(_)) => self.pause(),
                    Some(Event::End(_)) => return self.end().await.map(Some),
                    Some(Event::Start(_)) => return Err(invalid("audio already started")),
                    None => return Ok(None),
                },
                heard = running(&mut self.pass) => {
                    if let Some(transcription) = self.heard(heard).await? {
                        return Ok(Some(transcription));
                    }
                }
            }
        }
    }

    /// Buffers audio, dropping what the speaker has since talked past, and stops
    /// the companion once the speaker has talked for a while.
    async fn audio(&mut self, pcm: &[u8]) -> Result<()> {
        if !pcm.len().is_multiple_of(2) {
            return Err(invalid("audio must be 16-bit samples"));
        }
        if self.buffer.len() + pcm.len() > MAX_INPUT_BYTES {
            return Err(
                ApiError(ErrorCode::ResourceExhausted, "audio input too large".into()).into(),
            );
        }
        self.buffer.extend_from_slice(pcm);
        self.pass = None;
        let samples = self.buffer.len() as f64 / 2.;
        if Duration::from_secs_f64(samples / f64::from(self.rate)) >= INTERRUPT_AFTER {
            self.interrupt().await?;
        }
        Ok(())
    }

    /// Starts transcribing the audio so far, unless this pause already did.
    fn pause(&mut self) {
        if !self.buffer.is_empty() && self.pass.is_none() {
            self.pass = Some(Pass::Running(self.read()));
        }
    }

    /// Transcribes everything the speaker has said so far.
    fn read(&self) -> Reading {
        let (model, rate, pcm) = (self.model.clone(), self.rate, self.buffer.clone());
        Box::pin(async move { transcribe(&model, rate, pcm).await })
    }

    /// Keeps what a pause heard. Words stop the companion, unless they are only
    /// a backchannel, and start the draft of the reply to them.
    async fn heard(&mut self, heard: Result<String>) -> Result<Option<w::Transcription>> {
        let text = match heard {
            Ok(text) => text,
            Err(error) => {
                // The end reads the audio again, so nothing is lost yet.
                tracing::debug!(%error, "the transcript at a pause was skipped");
                self.pass = None;
                return Ok(None);
            }
        };
        let actionable = is_actionable_transcript(&text);
        let mut draft = None;
        if actionable {
            if !is_backchannel(&text) {
                self.interrupt().await?;
            }
            // One companion listens, so its reply can be drafted already.
            if let [companion] = self.companions.as_slice() {
                draft = Draft::of(&self.host, &companion.id, text.clone())
                    .await
                    .inspect_err(|error| tracing::debug!(%error, "the draft was not started"))
                    .ok();
            }
        }
        self.pass = Some(Pass::Heard {
            text: text.clone(),
            draft,
        });
        Ok(actionable.then(|| w::Transcription {
            text,
            ..Default::default()
        }))
    }

    /// The speaker finished: answers with the final transcript, and hands it to
    /// the companions on the device when it says something to them.
    async fn end(&mut self) -> Result<w::Transcription> {
        let clock = TurnClock::start();
        let (text, reused, draft) = self.transcript().await?;
        clock.reached(Milestone::Transcribed { reused });
        let mut answer = w::Transcription {
            text: text.clone(),
            is_final: true,
            ..Default::default()
        };
        // Noise, such as bare punctuation or "[雑音]", never starts a turn.
        if is_actionable_transcript(&text) {
            let device = self.device.clone();
            answer.id = self
                .host
                .call(async move |actor| submit(actor, &device, text, clock, draft).await)
                .await?;
        }
        Ok(answer)
    }

    /// The final transcript, whether a pause had already begun it, and the draft
    /// that pause started.
    async fn transcript(&mut self) -> Result<(String, bool, Option<Draft>)> {
        let (reading, reused) = match self.pass.take() {
            Some(Pass::Heard { text, draft }) => return Ok((text, true, draft)),
            Some(Pass::Running(reading)) => (reading, true),
            None => (self.read(), false),
        };
        Ok((reading.await?, reused, None))
    }

    /// Stops the companion that is speaking on this device, once.
    async fn interrupt(&mut self) -> Result<()> {
        if std::mem::replace(&mut self.interrupted, true) {
            return Ok(());
        }
        let device = self.device.clone();
        self.host
            .call(async move |actor| {
                utterance::silence(actor, &device);
                Ok(())
            })
            .await
    }
}

/// What the running pass hears. Without one there is nothing to wait for.
async fn running(pass: &mut Option<Pass>) -> Result<String> {
    match pass {
        Some(Pass::Running(reading)) => reading.await,
        _ => std::future::pending().await,
    }
}

/// Starts the turn that answers `text`, and names it. A backchannel to a
/// companion that is speaking or preparing its reply starts none, so that reply
/// goes on as it was.
async fn submit(
    actor: &mut Actor,
    device: &str,
    text: String,
    clock: TurnClock,
    draft: Option<Draft>,
) -> Result<String> {
    let companions = hearers(actor, device).await?;
    if !is_backchannel(&text) {
        utterance::silence(actor, device);
    } else if utterance::busy_on(actor, device) {
        return Ok(String::new());
    }
    actor.send_group(&companions, text, clock, draft).await
}

/// The companions who hear what is said on `device`. With nobody there the
/// voice is refused rather than heard by no one.
async fn hearers(actor: &Actor, device: &str) -> Result<Vec<w::Companion>> {
    let mut companions: Vec<w::Companion> = store::list(&mut *actor.db.acquire().await?).await?;
    companions.retain(|companion| actor.on_device(device).any(|here| here == companion.id));
    if companions.is_empty() || !actor.devices.contains_key(device) {
        return Err(denied("no companion is on the device"));
    }
    Ok(companions)
}

/// The transcription model, and the companions that hear a device through it.
///
/// The ear is the host's: whoever answers, one voice is heard once. What the reply
/// will need starts loading at once, while the speaker talks.
async fn resolve(host: &Host, device: String) -> Result<(Model, Vec<w::Companion>)> {
    let (hearing, companions) = host
        .call(async move |actor| {
            let companions = hearers(actor, &device).await?;
            let hearing = actor.assigned(None, Role::Transcription).await?;
            Ok((hearing, companions))
        })
        .await?;
    let model = hearing.open().await?;
    let companions = host
        .call(async move |actor| {
            let warmup = Warmup::read(actor, &companions).await;
            actor.jobs.spawn(warmup.run());
            Ok(companions)
        })
        .await?;
    Ok((model, companions))
}

/// What the companions on one device need to reply: the models they think with,
/// and the voices they speak with.
#[derive(Default)]
struct Warmup {
    dialogues: Vec<Assignment>,
    voices: Vec<SpeechSetup>,
}

impl Warmup {
    async fn read(actor: &mut Actor, companions: &[w::Companion]) -> Self {
        let mut warmup = Self::default();
        for companion in companions {
            if let Ok(dialogue) = actor.assigned(Some(companion), Role::Dialogue).await {
                warmup.dialogues.push(dialogue);
            }
            if let Ok(Some(setup)) = SpeechSetup::read(actor, &companion.id).await {
                warmup.voices.push(setup);
            }
        }
        warmup
    }

    async fn run(self) {
        for dialogue in self.dialogues {
            warmed(dialogue.open().await);
        }
        for setup in self.voices {
            warmed(setup.warm().await);
        }
    }
}

/// A model that was not warmed costs the reply one round-trip, and never fails
/// this turn.
fn warmed(model: Result<Model>) {
    if let Err(error) = model {
        tracing::debug!(%error, "a model was not warmed");
    }
}

/// One open input stream on a device. While any is open, a voice that has not
/// started there waits, so a reply never starts talking over the speaker; one
/// already playing goes on until the speaker is judged to interrupt.
///
/// Who is talking on a device is a signal between two jobs, so it is raised and
/// lowered here and nowhere else.
pub(crate) struct Listening {
    open: watch::Sender<HashMap<String, usize>>,
    device: String,
}

impl Listening {
    /// Counts one more open stream on `device`.
    pub(crate) fn start(host: &Host, device: String) -> Self {
        let open = host.listening.clone();
        open.send_modify(|open| *open.entry(device.clone()).or_default() += 1);
        Self { open, device }
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.open.send_modify(|open| {
            if let Some(streams) = open.get_mut(&self.device) {
                *streams -= 1;
                if *streams == 0 {
                    open.remove(&self.device);
                }
            }
        });
    }
}

/// Transcribes a recording heard at `rate`, which the engine expects at
/// [`TRANSCRIPTION_RATE`].
pub(crate) async fn transcribe(model: &Model, rate: u32, pcm: Vec<u8>) -> Result<String> {
    // A long recording would hold up every other task while it is resampled.
    let pcm = tokio::task::spawn_blocking(move || {
        ene_rpc::pcm::resample_pcm16_mono(&pcm, rate, TRANSCRIPTION_RATE)
    })
    .await
    .context("audio resampling task failed")??;
    model.transcribe(&pcm).await
}
