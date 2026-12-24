//! A host that listens and speaks, and the device at the other end of its wire:
//! what a test says into the microphone and hears out of the speaker.

use crate::{
    testing::{DEVICE, Scripted, Serving, TestHost, WAIT, assign_model, holds, until},
    voice::{AudioPacket, SpeechSetup, WIRE_RATE, latency::TurnClock},
};
use anyhow::{Context as _, Result};
use ene_rpc::{
    self as w, audio_input, audio_output::Event, model_selection::Role, pcm::VOICE_RATE,
};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};

/// The client a device reaches the host's voice service through.
type Client = w::VoiceServiceClient<connectrpc::client::HttpClient>;

/// A host that answers through scripted models, with the fixture voice on
/// `ene`, and the client of the device at its end.
pub(crate) struct TestVoice {
    pub host: TestHost,
    /// Everything the host sent to the devices that play it.
    pub audio: broadcast::Receiver<AudioPacket>,
    client: Client,
    _serving: Serving,
}

impl TestVoice {
    /// A host that answers `roles` through `models`, listening and speaking on
    /// the test device.
    pub(crate) async fn start(models: &Scripted, roles: &[Role]) -> Result<Self> {
        let host = TestHost::with(models, roles).await?;
        host.speak_as("ene").await?;
        host.device(Vec::new()).await?;
        let audio = host.audio.subscribe();
        let (serving, http, config) = host.served().await?;
        Ok(Self {
            host,
            audio,
            client: w::VoiceServiceClient::new(http, config),
            _serving: serving,
        })
    }

    /// Opens the microphone, which the test speaks into.
    pub(crate) async fn listen(&self) -> Result<Microphone> {
        let stream = self.client.input().await?;
        let (send, mut receive) = stream.into_split();
        let (heard, transcripts) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(message)) = receive.message::<w::Transcription>().await {
                if heard.send(message.to_owned_message()).is_err() {
                    break;
                }
            }
        });
        Ok(Microphone {
            send,
            heard: transcripts,
        })
    }

    /// Says one utterance without a pause, and answers what was heard.
    pub(crate) async fn hear(&self) -> Result<w::Transcription> {
        let mut microphone = self.listen().await?;
        microphone.say(opened()).await?;
        microphone.captured(8_000).await?;
        microphone.finish().await
    }
}

/// What a test has the companions of a host say.
impl TestHost {
    /// Gives `companion` the voice the scripted engine speaks in.
    pub(crate) async fn speak_as(&self, companion: &str) -> Result<()> {
        self.voice(companion, "fixture").await
    }

    /// Has `ene` speak through the engine behind `connection`, in its `voice`.
    pub(crate) async fn speak_through(&self, connection: w::Connection, voice: &str) -> Result<()> {
        let model = voice.to_owned();
        self.call(async move |actor| {
            assign_model(actor, connection, &model, &[Role::Synthesis]).await
        })
        .await?;
        self.voice("ene", voice).await
    }

    /// Gives `companion` one voice, for the model of the same name.
    async fn voice(&self, companion: &str, voice: &str) -> Result<()> {
        let (companion, voice) = (companion.to_owned(), voice.to_owned());
        self.call(async move |actor| {
            let mut spoken = actor.companion(&companion).await?;
            spoken.voices = vec![w::Voice {
                model: voice.clone(),
                voice,
                ..Default::default()
            }];
            actor.put_companion(spoken).await?;
            Ok(())
        })
        .await
    }

    /// Says `text` in the voice of `companion`, as a client asks it to.
    pub(crate) async fn speak(&self, companion: &str, text: &str) -> Result<()> {
        let request = w::SpeakRequest {
            companion_id: companion.into(),
            text: text.into(),
            ..Default::default()
        };
        self.call(async move |actor| crate::voice::speak(actor, request).await)
            .await?;
        Ok(())
    }

    /// Opens an utterance of `companion`, which the test hands its sentences.
    pub(crate) async fn open(&self, companion: &str) -> Result<mpsc::UnboundedSender<String>> {
        let companion = companion.to_owned();
        self.call(async move |actor| {
            let setup = SpeechSetup::read(actor, &companion).await?;
            let speaker = setup.context("nothing to speak with")?.prepare(&actor.host);
            crate::voice::open(actor, &companion, speaker, TurnClock::default())
                .await?
                .context("nobody hears the companion")
        })
        .await
    }

    /// Stops whatever `companion` is saying.
    pub(crate) async fn stop_speaking(&self, companion: &str) -> Result<()> {
        let companion = companion.to_owned();
        self.call(async move |actor| {
            crate::voice::stop_speech(actor, &companion);
            Ok(())
        })
        .await
    }

    /// The companion that holds the floor, or nobody.
    pub(crate) async fn speaking(&self) -> Result<Option<String>> {
        self.call(async |actor| Ok(actor.floor.as_ref().map(|floor| floor.companion.clone())))
            .await
    }

    /// Waits until nobody holds the floor, which is what the end of an utterance
    /// leaves.
    pub(crate) async fn quiet(&self) -> Result<()> {
        holds(async || Ok(self.speaking().await?.is_none())).await
    }

    /// Utters one spoken turn at `ene`, as a committed transcript does when one
    /// companion alone hears it, and answers the id of the turn it started.
    pub(crate) async fn utter(
        &self,
        text: &str,
        draft: Option<crate::chat::Draft>,
    ) -> Result<String> {
        let text = text.to_owned();
        self.call(async move |actor| {
            let companion = actor.companion("ene").await?;
            let clock = TurnClock::start();
            actor.send_group(&[companion], text, clock, draft).await
        })
        .await
    }
}

/// A microphone the test speaks into, and what the host answered it with.
pub(crate) struct Microphone {
    send: connectrpc::client::BidiSendHalf<w::AudioInput>,
    heard: mpsc::UnboundedReceiver<w::Transcription>,
}

impl Microphone {
    /// Sends one thing the microphone has to tell.
    pub(crate) async fn say(&mut self, event: audio_input::Event) -> Result<()> {
        let input = w::AudioInput {
            event: Some(event),
            ..Default::default()
        };
        self.send.send(input).await?;
        Ok(())
    }

    /// Sends `bytes` of captured audio.
    pub(crate) async fn captured(&mut self, bytes: usize) -> Result<()> {
        self.say(audio_input::Event::Pcm(vec![0; bytes])).await
    }

    /// The speaker pauses, which the host answers with what it heard so far.
    pub(crate) async fn pause(&mut self) -> Result<()> {
        self.say(audio_input::Event::Pause(Box::default())).await
    }

    /// The next thing the host answered the microphone with.
    pub(crate) async fn heard(&mut self) -> Result<w::Transcription> {
        tokio::time::timeout(WAIT, self.heard.recv())
            .await
            .context("the recognizer never answered")?
            .context("the host ended the stream without a transcript")
    }

    /// The speaker is done. Answers the transcript of all of it.
    pub(crate) async fn finish(mut self) -> Result<w::Transcription> {
        self.say(audio_input::Event::End(Box::default())).await?;
        self.send.close_send();
        loop {
            let heard = self.heard().await?;
            if heard.is_final {
                return Ok(heard);
            }
        }
    }

    /// Closes without saying that the speaker was done, as a client that went
    /// away does. Answers what the host made of it.
    pub(crate) async fn abandon(mut self) -> Result<w::Transcription> {
        self.send.close_send();
        self.heard().await
    }
}

/// The start of an utterance on the test device.
pub(crate) fn opened() -> audio_input::Event {
    opened_on(DEVICE)
}

/// The start of an utterance on the microphone of `device`.
pub(crate) fn opened_on(device: &str) -> audio_input::Event {
    w::AudioStart {
        device_id: device.into(),
        sample_rate: VOICE_RATE,
        ..Default::default()
    }
    .into()
}

/// Waits for the next audio a device is sent.
pub(crate) async fn audible(audio: &mut broadcast::Receiver<AudioPacket>) -> Result<AudioPacket> {
    until(async || {
        let packet = audio.recv().await?;
        let heard = matches!(packet.output.event, Some(Event::Audio(_)));
        Ok(heard.then_some(packet))
    })
    .await
}

/// One utterance as a device played it.
#[derive(Debug, Default)]
pub(crate) struct Played {
    pub device: String,
    pub pcm: Vec<u8>,
    /// The sample level of each sentence, in the order they were heard: the
    /// scripted engine says each at a level of its own.
    pub levels: Vec<u8>,
    /// Whether it was said to its end, rather than stopped.
    pub ended: bool,
}

/// Follows the utterance a device hears next to its end or its stop. After
/// [`audible`], that is the rest of the one it heard.
pub(crate) async fn played(audio: &mut broadcast::Receiver<AudioPacket>) -> Result<Played> {
    tokio::time::timeout(WAIT, async {
        let mut played = Played::default();
        loop {
            let AudioPacket { device_id, output } = audio.recv().await?;
            // Stopping a companion that says nothing names no utterance.
            if output.utterance_id.is_empty() {
                continue;
            }
            played.device = device_id;
            match output.event.context("a packet says nothing")? {
                Event::Audio(chunk) => {
                    let level = level(&chunk.pcm);
                    if level != 0 && played.levels.last() != Some(&level) {
                        played.levels.push(level);
                    }
                    played.pcm.extend(chunk.pcm);
                }
                Event::End(_) => {
                    played.ended = true;
                    return Ok(played);
                }
                Event::Stop(_) => return Ok(played),
            }
        }
    })
    .await
    .context("the utterance never ended")?
}

/// The level a piece of a sentence is heard at. A sentence that joins another is
/// ramped in, so its loudest sample tells, and not its first.
fn level(pcm: &[u8]) -> u8 {
    let samples = pcm.as_chunks::<2>().0.iter();
    let loudest = samples.map(|sample| i16::from_le_bytes(*sample)).max();
    loudest.map_or(0, |sample| u8::try_from(sample >> 8).unwrap_or_default())
}

/// How long a device takes to play `bytes` of audio.
pub(crate) fn playing(bytes: usize) -> Duration {
    Duration::from_secs_f64(bytes as f64 / 2. / f64::from(WIRE_RATE))
}
