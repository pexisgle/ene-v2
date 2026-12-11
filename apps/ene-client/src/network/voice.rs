//! Streaming speech-to-text: one `VoiceService/Input` stream per utterance.

use super::{Clients, Duration, HttpClient, Update, subscription, w};
use crate::sound::{PlaybackHandle, Segment, Signal, VoiceDiagnostics, VoiceEvent};
use std::sync::atomic::Ordering;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Audio chunks one utterance may buffer before the host has to catch up: 256
/// chunks are 25.6 s, so a slow local recognizer delays the interim text
/// instead of aborting the utterance.
const FEED_CAPACITY: usize = 256;

/// What the audio side feeds an open utterance.
enum Feed {
    Chunk {
        pcm: Vec<u8>,
        sample_rate: u32,
    },
    /// The detector heard a pause, so the audio so far is worth recognizing.
    Speculative,
    Commit {
        /// How long the end-of-turn evaluation took, reported to the host.
        turn_detect_ms: u32,
    },
}

/// What the stream reports back once the host answered.
enum Report {
    Text {
        utterance: u64,
        text: String,
        is_final: bool,
        diagnostic: bool,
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
    /// The output device, so a barge-in stops the reply without a detour.
    playback: PlaybackHandle,
    /// Set by the recognizer when it already knows where the turn ends.
    early_commit: Signal,
}

impl Sources {
    /// A hint names one pause, so a conversation that ended drops it.
    fn clear_hint(&self) {
        self.early_commit.store(false, Ordering::Relaxed);
    }
}

/// What the desktop hands the voice worker.
pub(super) struct Wiring {
    pub events: mpsc::UnboundedReceiver<VoiceEvent>,
    pub clients: watch::Receiver<Option<Clients>>,
    pub activations: watch::Receiver<Vec<w::Activation>>,
    pub device: String,
    pub playback: PlaybackHandle,
    pub early_commit: Signal,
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
        early_commit,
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
        early_commit,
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
                Some(report) => state.report(report, &updates).await,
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
    diagnostic: bool,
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
            VoiceEvent::Segment(segment) => {
                if matches!(
                    segment,
                    Segment::Start {
                        diagnostic: false,
                        ..
                    }
                ) {
                    // The reply stops here, before the host even hears of it.
                    sources.playback.interrupt();
                    if sources.clients.borrow().is_some() {
                        let _closed = updates.send(Update::BargeIn).await;
                    }
                }
                self.segment(segment, sources).await;
            }
        }
        self.publish(updates).await;
    }

    async fn segment(&mut self, segment: Segment, sources: &Sources) {
        match segment {
            Segment::Start {
                diagnostic,
                batch_only,
            } => {
                sources.clear_hint();
                self.start(diagnostic, batch_only, sources);
            }
            Segment::Chunk {
                pcm,
                rate,
                diagnostic,
            } => {
                if diagnostic != self.diagnostic {
                    return;
                }
                let Some(feed) = self.feed.as_ref() else {
                    return;
                };
                let sent = feed
                    .try_send(Feed::Chunk {
                        pcm,
                        sample_rate: rate,
                    })
                    .map_err(|error| match error {
                        mpsc::error::TrySendError::Full(_) => "送信待ちが上限に達しました",
                        mpsc::error::TrySendError::Closed(_) => "音声ストリームが切断されました",
                    });
                match sent {
                    Ok(()) => {}
                    Err(reason) => self.fail(reason),
                }
            }
            Segment::Speculative { diagnostic } => {
                if diagnostic != self.diagnostic {
                    return;
                }
                let Some(feed) = self.feed.as_ref() else {
                    return;
                };
                // A hint is optional: losing it only costs the early start.
                let _sent = feed.try_send(Feed::Speculative);
            }
            Segment::Commit {
                diagnostic,
                turn_detect_ms,
            } => {
                sources.clear_hint();
                if diagnostic != self.diagnostic {
                    self.stop();
                    return;
                }
                self.diagnostics.stt_status = "認識中".into();
                if let Some(feed) = self.feed.take()
                    && feed.send(Feed::Commit { turn_detect_ms }).await.is_err()
                {
                    self.fail("認識要求を送信できませんでした");
                }
            }
            Segment::Cancel => {
                sources.clear_hint();
                self.stop();
            }
            // The capture worker routes a TurnEval to the Smart Turn thread
            // itself, so it never travels over this stream.
            Segment::TurnEval { .. } => {}
        }
    }

    fn start(&mut self, diagnostic: bool, batch_only: bool, sources: &Sources) {
        self.stop();
        self.diagnostic = diagnostic;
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
            w::AudioInput {
                device_id: sources.device.clone(),
                generation,
                diagnostic,
                batch_only,
                ..Default::default()
            },
            self.utterance,
            feeds,
            Feedback {
                reports: sources.reports.clone(),
                early_commit: sources.early_commit.clone(),
            },
            cancel,
        ));
    }

    /// Ends the current utterance and cancels its stream.
    fn stop(&mut self) {
        self.feed = None;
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

    async fn report(&mut self, report: Report, updates: &mpsc::Sender<Update>) {
        match report {
            Report::Text {
                utterance,
                text,
                is_final,
                diagnostic,
            } => {
                if utterance != self.utterance {
                    return;
                }
                self.transcribed(text, is_final, diagnostic, updates).await;
            }
            Report::Ended { utterance, error } => {
                if utterance != self.utterance {
                    return;
                }
                if let Some(error) = error {
                    self.fail(&error);
                    self.publish(updates).await;
                }
            }
        }
    }

    async fn transcribed(
        &mut self,
        text: String,
        is_final: bool,
        diagnostic: bool,
        updates: &mpsc::Sender<Update>,
    ) {
        if is_final {
            self.diagnostics.stt_status = "認識完了".into();
            self.diagnostics.interim_text.clear();
        } else if !text.trim().is_empty() {
            self.diagnostics.stt_status = "認識中（途中）".into();
            self.diagnostics.interim_text.clone_from(&text);
        }
        let update = Update::Transcription {
            text,
            is_final,
            diagnostic,
        };
        let _closed = updates.send(update).await;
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

/// What one utterance reports back: its transcriptions, and the host's hint
/// that the turn is complete.
struct Feedback {
    reports: mpsc::UnboundedSender<Report>,
    early_commit: Signal,
}

impl Feedback {
    /// Ends the utterance here, in the one place the reports are sent.
    fn ended(&self, utterance: u64, error: Option<String>) {
        let _closed = self.reports.send(Report::Ended { utterance, error });
    }
}

/// How the sending half of an utterance finished.
enum Sent {
    /// The commit reached the host; wait for the final transcriptions.
    Commit,
    /// The stream ended before a commit, reporting why if it failed.
    Ended(Option<String>),
}

/// Sends audio and reads transcriptions on independent halves of one RPC.
///
/// The task always reports back, so a refused connection or a broken stream
/// becomes a visible status instead of a silently stuck utterance.
async fn stream(
    voice: w::VoiceServiceClient<HttpClient>,
    binding: w::AudioInput,
    utterance: u64,
    feeds: mpsc::Receiver<Feed>,
    feedback: Feedback,
    cancel: CancellationToken,
) {
    let error = talk(voice, binding, utterance, feeds, &feedback, &cancel).await;
    feedback.ended(utterance, error);
}

/// Runs one utterance until it commits, fails or is cancelled.
async fn talk(
    voice: w::VoiceServiceClient<HttpClient>,
    binding: w::AudioInput,
    utterance: u64,
    mut feeds: mpsc::Receiver<Feed>,
    feedback: &Feedback,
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
    let diagnostic = binding.diagnostic;
    let sending = async move {
        if !diagnostic {
            let interrupt = w::AudioInput {
                interrupt: true,
                ..binding.clone()
            };
            if send.send(interrupt).await.is_err() {
                return Sent::Ended(Some("音声ストリームを開けませんでした".into()));
            }
        }
        let mut rate = 0;
        while let Some(feed) = feeds.recv().await {
            match feed {
                Feed::Chunk { pcm, sample_rate } => {
                    rate = sample_rate;
                    let chunk = w::AudioInput {
                        sample_rate,
                        pcm,
                        ..binding.clone()
                    };
                    if send.send(chunk).await.is_err() {
                        return Sent::Ended(Some("音声を送信できませんでした".into()));
                    }
                }
                Feed::Speculative => {
                    let hint = w::AudioInput {
                        sample_rate: rate,
                        speculative: true,
                        ..binding.clone()
                    };
                    if send.send(hint).await.is_err() {
                        return Sent::Ended(Some("音声を送信できませんでした".into()));
                    }
                }
                Feed::Commit { turn_detect_ms } => {
                    let commit = w::AudioInput {
                        sample_rate: rate,
                        commit: true,
                        turn_detect_ms,
                        ..binding
                    };
                    if let Err(error) = send.send(commit).await {
                        tracing::debug!(%error, "the speech commit was rejected");
                        return Sent::Ended(Some("認識要求が拒否されました".into()));
                    }
                    send.close_send();
                    return Sent::Commit;
                }
            }
        }
        Sent::Ended(None)
    };
    let receiving = async {
        loop {
            match receive.message::<w::Transcription>().await {
                Ok(Some(transcription)) => {
                    let message = transcription.to_owned_message();
                    if !message.is_final && message.turn_complete_hint {
                        feedback.early_commit.store(true, Ordering::Relaxed);
                    }
                    let report = Report::Text {
                        utterance,
                        text: message.text,
                        is_final: message.is_final,
                        diagnostic,
                    };
                    if feedback.reports.send(report).is_err() {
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
    let mut committed = false;
    let mut failure = None;
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        sent = sending => match sent {
            Sent::Commit => committed = true,
            Sent::Ended(reason) => failure = reason,
        },
        reason = &mut receiving => failure = reason,
    }
    if committed && failure.is_none() {
        failure = receiving.await;
    }
    failure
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

    /// The hint a recognizer sets when it knows the turn is complete.
    fn hint() -> Signal {
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))
    }
    use connectrpc::{Response, Router, Server, ServiceStream, bidi_streaming_handler_fn};
    use futures_util::StreamExt as _;

    #[tokio::test]
    async fn transcription_reaches_the_desktop_before_commit() -> anyhow::Result<()> {
        let router = Router::new().route_bidi_stream(
            "ene.host.v2.VoiceService",
            "Input",
            bidi_streaming_handler_fn(|_, requests: ServiceStream<w::AudioInput>| async move {
                let replies: ServiceStream<w::Transcription> = Box::pin(requests.map(|request| {
                    let input = request?;
                    Ok(w::Transcription {
                        text: if input.commit {
                            format!("finished {}:{}", input.turn_detect_ms, input.batch_only)
                        } else {
                            "partial".into()
                        },
                        is_final: input.commit,
                        ..Default::default()
                    })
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
        let binding = w::AudioInput {
            device_id: "desktop".into(),
            generation: 1,
            diagnostic: true,
            batch_only: true,
            ..Default::default()
        };
        let capture = tokio::spawn(stream(
            voice,
            binding,
            1,
            feeds,
            Feedback {
                reports,
                early_commit: hint(),
            },
            CancellationToken::new(),
        ));
        feed.send(Feed::Chunk {
            pcm: vec![0, 0],
            sample_rate: 24_000,
        })
        .await?;

        let mut state = State {
            utterance: 1,
            ..Default::default()
        };
        let (updates, mut displayed) = mpsc::channel(8);
        let partial = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await?
            .context("partial transcription")?;
        state.report(partial, &updates).await;
        assert_eq!(state.diagnostics.interim_text, "partial");
        assert!(
            matches!(displayed.try_recv()?, Update::Transcription { text, is_final: false, diagnostic: true } if text == "partial")
        );

        feed.send(Feed::Commit { turn_detect_ms: 42 }).await?;
        let final_reply = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await?
            .context("final transcription")?;
        assert!(matches!(
            &final_reply,
            Report::Text {
                text,
                is_final: true,
                ..
            } if text == "finished 42:true"
        ));
        state.stop();
        state.report(final_reply, &updates).await;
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
            w::AudioInput {
                device_id: "desktop".into(),
                generation: 1,
                diagnostic: true,
                ..Default::default()
            },
            3,
            feeds,
            Feedback {
                reports,
                early_commit: hint(),
            },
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
