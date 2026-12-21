//! Streaming speech-to-text: one `VoiceService/Input` stream per utterance.

use super::{Clients, Duration, HttpClient, Update, subscription, w};
use crate::sound::{PlaybackHandle, Segment, VoiceDiagnostics, VoiceEvent};
use ene_rpc::pcm::VOICE_RATE;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Audio chunks one utterance may buffer before the host has to catch up: 256
/// chunks are 10 s, so a slow local recognizer delays the interim text
/// instead of aborting the utterance.
const FEED_CAPACITY: usize = 256;

/// What the audio side feeds an open utterance: everything after its start.
#[derive(Debug)]
enum Feed {
    Pcm(Vec<u8>),
    Pause,
    End,
}

impl From<Feed> for w::audio_input::Event {
    fn from(feed: Feed) -> Self {
        match feed {
            Feed::Pcm(pcm) => Self::Pcm(pcm),
            Feed::Pause => Self::Pause(Box::default()),
            Feed::End => Self::End(Box::default()),
        }
    }
}

/// What the stream reports back once the host answered.
enum Report {
    Text {
        utterance: u64,
        text: String,
        is_final: bool,
    },
    /// The utterance ended without a final transcription.
    Ended {
        utterance: u64,
        error: Option<String>,
    },
}

/// Everything the worker needs but does not own.
struct Sources {
    clients: watch::Receiver<Option<Clients>>,
    activations: watch::Receiver<Vec<super::w::Activation>>,
    device: String,
    reports: mpsc::UnboundedSender<Report>,
    /// The output device: a reply plays quietly while the user speaks, and a
    /// microphone test plays its recording back.
    playback: PlaybackHandle,
}

/// What the desktop hands the voice worker.
pub(super) struct Wiring {
    pub events: mpsc::UnboundedReceiver<VoiceEvent>,
    pub clients: watch::Receiver<Option<Clients>>,
    pub activations: watch::Receiver<Vec<w::Activation>>,
    pub device: String,
    pub playback: PlaybackHandle,
    pub updates: mpsc::Sender<Update>,
    pub stop: CancellationToken,
}

/// Forwards microphone segments into the host and diagnostics into the UI.
pub(super) async fn worker(wiring: Wiring) {
    let Wiring {
        mut events,
        clients,
        activations,
        device,
        playback,
        updates,
        stop,
    } = wiring;
    let (reports, mut reported) = mpsc::unbounded_channel();
    let sources = Sources {
        clients,
        activations,
        device,
        reports,
        playback,
    };
    let mut state = State::default();
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            event = events.recv() => match event {
                Some(event) => state.event(event, &sources, &updates).await,
                None => break,
            },
            report = reported.recv() => match report {
                Some(report) => state.report(report, &sources, &updates).await,
                None => break,
            },
        }
    }
    state.stop();
}

#[derive(Default)]
struct State {
    diagnostics: VoiceDiagnostics,
    emitted: VoiceDiagnostics,
    feed: Option<mpsc::Sender<Feed>>,
    cancel: Option<CancellationToken>,
    utterance: u64,
    /// A microphone test's audio, played back once it ends.
    recording: Option<Vec<u8>>,
    audible: bool,
}

impl State {
    async fn event(
        &mut self,
        event: VoiceEvent,
        sources: &Sources,
        updates: &mpsc::Sender<Update>,
    ) {
        match event {
            VoiceEvent::Ready => {
                self.diagnostics.mic_ready = true;
                self.diagnostics.mic_error = None;
                self.diagnostics.stt_status = "待機中".into();
            }
            VoiceEvent::Failed(error) => {
                self.diagnostics.mic_ready = false;
                self.diagnostics.mic_error = Some(error);
                self.diagnostics.gate_open = false;
                self.stop();
            }
            VoiceEvent::State(meter) => {
                self.audible = meter.audible();
                self.diagnostics.input_level = meter.level;
                self.diagnostics.muted = meter.muted;
                self.diagnostics.auto_vad = meter.automatic;
                self.diagnostics.gate_open = meter.gate;
            }
            VoiceEvent::EngineStatus(label) => {
                self.diagnostics.engine_label = label;
            }
            VoiceEvent::Segment(segment) => self.segment(segment, sources).await,
        }
        self.publish(updates).await;
    }

    async fn segment(&mut self, segment: Segment, sources: &Sources) {
        let feed = match segment {
            Segment::Start {
                diagnostic,
                push_to_talk,
            } => {
                self.stop();
                if diagnostic {
                    self.recording = Some(Vec::new());
                    self.diagnostics.stt_status = "録音中".into();
                } else {
                    // The host decides whether the reply stops; until then it
                    // only steps back.
                    sources.playback.duck(true);
                    self.start(push_to_talk, sources);
                }
                return;
            }
            Segment::Chunk { pcm } => {
                if let Some(recording) = self.recording.as_mut() {
                    recording.extend_from_slice(&pcm);
                    return;
                }
                Feed::Pcm(pcm)
            }
            Segment::Pause => Feed::Pause,
            Segment::Commit => {
                if let Some(pcm) = self.recording.take() {
                    self.play_back(pcm, sources);
                    return;
                }
                if self.feed.is_none() {
                    sources.playback.duck(false);
                    return;
                }
                self.diagnostics.stt_status = "認識中".into();
                Feed::End
            }
            Segment::Cancel => {
                sources.playback.duck(false);
                self.stop();
                return;
            }
            // The capture worker routes a TurnEval to the Smart Turn thread
            // itself, so it never travels over this stream.
            Segment::TurnEval { .. } => return,
        };
        let end = matches!(feed, Feed::End);
        let Some(sender) = (if end {
            self.feed.take()
        } else {
            self.feed.clone()
        }) else {
            return;
        };
        let sent = sender.try_send(feed).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => "送信待ちが上限に達しました",
            mpsc::error::TrySendError::Closed(_) => "音声ストリームが切断されました",
        });
        if let Err(reason) = sent {
            sources.playback.duck(false);
            self.fail(reason);
        }
    }

    /// Plays a microphone test back through the speaker, never the host.
    fn play_back(&mut self, pcm: Vec<u8>, sources: &Sources) {
        self.diagnostics.stt_status = "再生中".into();
        sources.playback.push(&w::AudioOutput {
            utterance_id: format!("mic-test-{}", self.utterance),
            pcm,
            sample_rate: VOICE_RATE,
            end: true,
            ..Default::default()
        });
    }

    fn start(&mut self, push_to_talk: bool, sources: &Sources) {
        self.diagnostics.gate_open = true;
        let Some(clients) = sources.clients.borrow().clone() else {
            self.diagnostics.stt_status = "未接続".into();
            return;
        };
        let Some(generation) = sources
            .activations
            .borrow()
            .iter()
            .find(|active| active.device_id == sources.device)
            .map(|active| active.generation)
        else {
            self.diagnostics.stt_status = "対象のコンパニオンがいません".into();
            return;
        };
        let (feed, feeds) = mpsc::channel(FEED_CAPACITY);
        let cancel = CancellationToken::new();
        self.feed = Some(feed);
        self.cancel = Some(cancel.clone());
        self.diagnostics.stt_status = "送信中".into();
        tokio::spawn(stream(
            clients.voice,
            w::AudioStart {
                device_id: sources.device.clone(),
                generation,
                sample_rate: VOICE_RATE,
                push_to_talk,
                ..Default::default()
            },
            self.utterance,
            feeds,
            sources.reports.clone(),
            cancel,
        ));
    }

    /// Ends the current utterance and cancels its stream.
    fn stop(&mut self) {
        self.feed = None;
        self.recording = None;
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.utterance += 1;
        self.diagnostics.interim_text.clear();
        self.diagnostics.stt_status = "待機中".into();
    }

    /// Ends the current utterance after a transport failure.
    fn fail(&mut self, reason: &str) {
        self.stop();
        self.diagnostics.stt_status = format!("認識できません: {reason}");
    }

    async fn report(&mut self, report: Report, sources: &Sources, updates: &mpsc::Sender<Update>) {
        match report {
            Report::Text {
                utterance,
                text,
                is_final,
            } => {
                if utterance != self.utterance {
                    return;
                }
                if is_final {
                    self.diagnostics.stt_status = "認識完了".into();
                    self.diagnostics.interim_text.clear();
                } else if !text.trim().is_empty() {
                    self.diagnostics.stt_status = "認識中（途中）".into();
                    self.diagnostics.interim_text.clone_from(&text);
                }
                let _closed = updates.send(Update::Transcription { text, is_final }).await;
            }
            Report::Ended { utterance, error } => {
                if utterance != self.utterance {
                    return;
                }
                // The host answered without a stop, so the reply plays on at
                // its own volume.
                sources.playback.duck(false);
                let Some(error) = error else {
                    return;
                };
                self.fail(&error);
            }
        }
        self.publish(updates).await;
    }

    /// Sends diagnostics only when the UI would actually change.
    async fn publish(&mut self, updates: &mpsc::Sender<Update>) {
        let mut next = self.diagnostics.clone();
        if next.differs_only_in_level(&self.emitted) {
            let moved = next.input_level.abs_diff(self.emitted.input_level) >= 2;
            if !self.audible || !moved {
                return;
            }
        } else if !self.audible {
            next.input_level = self.emitted.input_level;
        }
        if next == self.emitted {
            return;
        }
        self.emitted = next.clone();
        let _closed = updates.send(Update::Voice(next)).await;
    }
}

/// Sends audio and reads transcriptions on independent halves of one RPC.
///
/// The task always reports back, so a refused connection or a broken stream
/// becomes a visible status instead of a silently stuck utterance.
async fn stream(
    voice: w::VoiceServiceClient<HttpClient>,
    start: w::AudioStart,
    utterance: u64,
    feeds: mpsc::Receiver<Feed>,
    reports: mpsc::UnboundedSender<Report>,
    cancel: CancellationToken,
) {
    let error = talk(voice, start, utterance, feeds, &reports, &cancel).await;
    let _closed = reports.send(Report::Ended { utterance, error });
}

/// Runs one utterance until it ends, fails or is cancelled.
async fn talk(
    voice: w::VoiceServiceClient<HttpClient>,
    start: w::AudioStart,
    utterance: u64,
    mut feeds: mpsc::Receiver<Feed>,
    reports: &mpsc::UnboundedSender<Report>,
    cancel: &CancellationToken,
) -> Option<String> {
    let stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return None,
        opened = voice.input() => match opened {
            Ok(stream) => stream,
            Err(error) => return Some(error.to_string()),
        },
    };
    let (mut send, mut receive) = stream.into_split();
    let sending = async move {
        let mut event = w::audio_input::Event::from(start);
        loop {
            let end = matches!(event, w::audio_input::Event::End(_));
            let input = w::AudioInput {
                event: Some(event),
                ..Default::default()
            };
            if let Err(error) = send.send(input).await {
                tracing::debug!(%error, "the voice input was rejected");
                return Err("音声を送信できませんでした".to_owned());
            }
            if end {
                send.close_send();
                return Ok(());
            }
            // A closed feed is an utterance dropped without its end, which the
            // host discards.
            let Some(feed) = feeds.recv().await else {
                return Err(String::new());
            };
            event = feed.into();
        }
    };
    let receiving = async {
        loop {
            match receive.message::<w::Transcription>().await {
                Ok(Some(transcription)) => {
                    let message = transcription.to_owned_message();
                    let report = Report::Text {
                        utterance,
                        text: message.text,
                        is_final: message.is_final,
                    };
                    if reports.send(report).is_err() {
                        return None;
                    }
                }
                Ok(None) => return None,
                Err(error) => {
                    tracing::debug!(%error, "the speech stream failed");
                    return Some("音声認識に失敗しました".to_owned());
                }
            }
        }
    };
    tokio::pin!(receiving);
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        sent = sending => match sent {
            Ok(()) => receiving.await,
            Err(reason) => (!reason.is_empty()).then_some(reason),
        },
        reason = &mut receiving => reason,
    }
}

pub(super) async fn audio_worker(
    clients: Clients,
    device: String,
    mut enabled: watch::Receiver<bool>,
    playback: PlaybackHandle,
    stop: CancellationToken,
) {
    loop {
        let yes = *enabled.borrow_and_update();
        if yes {
            let stream = async {
                let mut stream = clients.voice.output(subscription(&device)).await?;
                while let Some(message) = stream.message::<w::AudioOutput>().await? {
                    // The playback thread owns the device, so a packet never
                    // passes through the render loop.
                    playback.push(&message.to_owned_message());
                }
                Ok::<_, connectrpc::ConnectError>(())
            };
            tokio::select! {
                () = stop.cancelled() => break,
                changed = enabled.changed() => { if changed.is_err() { break; } }
                _ = stream => tokio::time::sleep(Duration::from_millis(500)).await,
            }
            playback.interrupt();
        } else {
            tokio::select! {
                () = stop.cancelled() => break,
                changed = enabled.changed() => { if changed.is_err() { break; } }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use connectrpc::{Response, Router, Server, ServiceStream, bidi_streaming_handler_fn};
    use futures_util::StreamExt as _;

    fn opened() -> w::AudioStart {
        w::AudioStart {
            device_id: "desktop".into(),
            generation: 1,
            sample_rate: VOICE_RATE,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn transcription_reaches_the_desktop_before_the_end() -> anyhow::Result<()> {
        let router = Router::new().route_bidi_stream(
            "ene.host.v2.VoiceService",
            "Input",
            bidi_streaming_handler_fn(|_, requests: ServiceStream<w::AudioInput>| async move {
                let replies: ServiceStream<w::Transcription> =
                    Box::pin(requests.filter_map(|request| async move {
                        let text = match request.map(|input| input.event) {
                            Err(error) => return Some(Err(error)),
                            Ok(Some(w::audio_input::Event::Pause(_))) => "partial",
                            Ok(Some(w::audio_input::Event::End(_))) => "finished",
                            Ok(_) => return None,
                        };
                        Some(Ok(w::Transcription {
                            text: text.into(),
                            is_final: text == "finished",
                            ..Default::default()
                        }))
                    }));
                Response::ok(replies)
            }),
        );
        let server = Server::bind("127.0.0.1:0")
            .await
            .map_err(anyhow::Error::from_boxed)?;
        let endpoint = format!("http://{}", server.local_addr()?);
        let server = tokio::spawn(server.serve(router));
        let voice = w::VoiceServiceClient::new(
            HttpClient::plaintext_http2_only(),
            connectrpc::client::ClientConfig::new(endpoint.parse()?),
        );
        let (feed, feeds) = mpsc::channel(4);
        let (reports, mut reported) = mpsc::unbounded_channel();
        let capture = tokio::spawn(stream(
            voice,
            opened(),
            1,
            feeds,
            reports,
            CancellationToken::new(),
        ));
        feed.send(Feed::Pcm(vec![0, 0])).await?;
        feed.send(Feed::Pause).await?;

        let mut state = State {
            utterance: 1,
            ..Default::default()
        };
        let (updates, mut displayed) = mpsc::channel(8);
        let sources = Sources {
            clients: watch::channel(None).1,
            activations: watch::channel(Vec::new()).1,
            device: "desktop".into(),
            reports: mpsc::unbounded_channel().0,
            playback: PlaybackHandle::spawn(Default::default(), false, updates.clone()),
        };
        let partial = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await?
            .context("partial transcription")?;
        state.report(partial, &sources, &updates).await;
        assert_eq!(state.diagnostics.interim_text, "partial");
        assert!(
            matches!(displayed.try_recv()?, Update::Transcription { text, is_final: false } if text == "partial")
        );

        feed.send(Feed::End).await?;
        let final_reply = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await?
            .context("final transcription")?;
        assert!(matches!(
            &final_reply,
            Report::Text {
                text,
                is_final: true,
                ..
            } if text == "finished"
        ));
        state.stop();
        state.report(final_reply, &sources, &updates).await;
        assert_eq!(state.diagnostics.stt_status, "待機中");
        tokio::time::timeout(Duration::from_secs(5), capture).await??;
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_stream_is_reported_instead_of_hanging() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        drop(listener);
        let voice = w::VoiceServiceClient::new(
            HttpClient::plaintext_http2_only(),
            connectrpc::client::ClientConfig::new(endpoint.parse()?),
        );
        let (_feed, feeds) = mpsc::channel(1);
        let (reports, mut reported) = mpsc::unbounded_channel();
        tokio::spawn(stream(
            voice,
            opened(),
            3,
            feeds,
            reports,
            CancellationToken::new(),
        ));
        let report = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await?
            .context("failure report")?;
        assert!(matches!(
            report,
            Report::Ended {
                utterance: 3,
                error: Some(_)
            }
        ));
        Ok(())
    }
}
