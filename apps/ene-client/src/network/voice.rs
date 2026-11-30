//! Streaming speech-to-text: one `VoiceService/Input` stream per utterance.

use super::{Clients, Duration, HttpClient, Update, subscription, w};
use crate::sound::{Segment, VoiceDiagnostics, VoiceEvent};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// What the audio side feeds an open utterance.
enum Feed {
    Chunk { pcm: Vec<u8>, sample_rate: u32 },
    Commit,
}

/// What the stream reports back once the host answered.
struct Outcome {
    utterance: u64,
    text: String,
    is_final: bool,
    diagnostic: bool,
}

/// Everything the worker needs but does not own.
struct Sources {
    clients: watch::Receiver<Option<Clients>>,
    activations: watch::Receiver<Vec<super::w::Activation>>,
    device: String,
    outcomes: mpsc::UnboundedSender<Outcome>,
}

/// Forwards microphone segments into the host and diagnostics into the UI.
pub(super) async fn worker(
    mut events: mpsc::UnboundedReceiver<VoiceEvent>,
    clients: watch::Receiver<Option<Clients>>,
    activations: watch::Receiver<Vec<super::w::Activation>>,
    device: String,
    updates: mpsc::Sender<Update>,
    stop: CancellationToken,
) {
    let (outcomes, mut reported) = mpsc::unbounded_channel();
    let sources = Sources {
        clients,
        activations,
        device,
        outcomes,
    };
    let mut state = State::default();
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            event = events.recv() => match event {
                Some(event) => state.event(event, &sources, &updates).await,
                None => break,
            },
            outcome = reported.recv() => match outcome {
                Some(outcome) => state.outcome(outcome, &updates).await,
                None => break,
            },
        }
    }
}

#[derive(Default)]
struct State {
    diagnostics: VoiceDiagnostics,
    emitted: VoiceDiagnostics,
    feed: Option<mpsc::UnboundedSender<Feed>>,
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
            }
            VoiceEvent::State(meter) => {
                self.audible = meter.audible();
                self.diagnostics.input_level = meter.level;
                self.diagnostics.muted = meter.muted;
                self.diagnostics.auto_vad = meter.automatic;
                self.diagnostics.gate_open = meter.gate;
            }
            VoiceEvent::Segment(segment) => {
                if matches!(segment, Segment::Start { diagnostic: false })
                    && sources.clients.borrow().is_some()
                {
                    let _closed = updates.send(Update::BargeIn).await;
                }
                self.segment(segment, sources);
            }
        }
        self.publish(updates).await;
    }

    fn segment(&mut self, segment: Segment, sources: &Sources) {
        match segment {
            Segment::Start { diagnostic } => self.start(diagnostic, sources),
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
                self.diagnostics.bytes_sent =
                    self.diagnostics.bytes_sent.saturating_add(pcm.len() as u64);
                let _closed = feed.send(Feed::Chunk {
                    pcm,
                    sample_rate: rate,
                });
            }
            Segment::Commit { diagnostic } => {
                if diagnostic != self.diagnostic {
                    self.stop();
                    return;
                }
                self.diagnostics.stt_status = "認識中".into();
                if let Some(feed) = self.feed.take() {
                    let _closed = feed.send(Feed::Commit);
                }
            }
            Segment::Cancel => self.stop(),
        }
    }

    fn start(&mut self, diagnostic: bool, sources: &Sources) {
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
        let (feed, feeds) = mpsc::unbounded_channel();
        self.feed = Some(feed);
        self.diagnostics.stt_status = "送信中".into();
        tokio::spawn(stream(
            clients.voice,
            w::AudioInput {
                device_id: sources.device.clone(),
                generation,
                diagnostic,
                ..Default::default()
            },
            self.utterance,
            feeds,
            sources.outcomes.clone(),
        ));
    }

    fn stop(&mut self) {
        self.feed = None;
        self.utterance += 1;
        self.diagnostics.interim_text.clear();
        self.diagnostics.stt_status = "待機中".into();
    }

    async fn outcome(&mut self, outcome: Outcome, updates: &mpsc::Sender<Update>) {
        if outcome.utterance != self.utterance {
            return;
        }
        if outcome.is_final {
            self.diagnostics.stt_status = "認識完了".into();
            self.diagnostics.interim_text.clear();
            self.diagnostics.remember(outcome.text.clone());
        } else if !outcome.text.trim().is_empty() {
            self.diagnostics.stt_status = "認識中（途中）".into();
            self.diagnostics.interim_text.clone_from(&outcome.text);
        }
        let diagnostic = outcome.diagnostic;
        let update = Update::Transcription {
            text: outcome.text,
            is_final: outcome.is_final,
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

/// Sends audio and reads transcriptions on independent halves of one RPC.
async fn stream(
    voice: w::VoiceServiceClient<HttpClient>,
    binding: w::AudioInput,
    utterance: u64,
    mut feeds: mpsc::UnboundedReceiver<Feed>,
    outcomes: mpsc::UnboundedSender<Outcome>,
) {
    let Ok(stream) = voice.input().await else {
        return;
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
                return false;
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
                        return false;
                    }
                }
                Feed::Commit => {
                    let commit = w::AudioInput {
                        sample_rate: rate,
                        commit: true,
                        request_key: super::id(),
                        ..binding
                    };
                    if let Err(error) = send.send(commit).await {
                        tracing::debug!(%error, "the speech commit was rejected");
                        return false;
                    }
                    send.close_send();
                    return true;
                }
            }
        }
        false
    };
    let receiving = async move {
        while let Ok(Some(transcription)) = receive.message::<w::Transcription>().await {
            let message = transcription.to_owned_message();
            let outcome = Outcome {
                utterance,
                text: message.text,
                is_final: message.is_final,
                diagnostic,
            };
            if outcomes.send(outcome).is_err() {
                return;
            }
        }
    };
    tokio::pin!(receiving);
    tokio::select! {
        committed = sending => {
            if committed {
                receiving.await;
            }
        }
        () = &mut receiving => {}
    }
}

pub(super) async fn audio_worker(
    clients: Clients,
    device: String,
    mut enabled: watch::Receiver<bool>,
    updates: mpsc::Sender<Update>,
    stop: CancellationToken,
) {
    loop {
        let yes = *enabled.borrow_and_update();
        if yes {
            let stream = async {
                let mut stream = clients.voice.output(subscription(&device, 0)).await?;
                while let Some(message) = stream.message::<w::AudioOutput>().await? {
                    if updates
                        .send(Update::Audio(message.to_owned_message()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok::<_, connectrpc::ConnectError>(())
            };
            tokio::select! {
                () = stop.cancelled() => break,
                changed = enabled.changed() => { if changed.is_err() { break; } }
                _ = stream => tokio::time::sleep(Duration::from_millis(500)).await,
            }
            let _closed = updates
                .send(Update::Audio(w::AudioOutput {
                    stop: true,
                    ..Default::default()
                }))
                .await;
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

    #[tokio::test]
    async fn transcription_reaches_the_desktop_before_commit() -> anyhow::Result<()> {
        let router = Router::new().route_bidi_stream(
            "ene.host.v2.VoiceService",
            "Input",
            bidi_streaming_handler_fn(|_, requests: ServiceStream<w::AudioInput>| async move {
                let replies: ServiceStream<w::Transcription> = Box::pin(requests.map(|request| {
                    let input = request?;
                    Ok(w::Transcription {
                        text: if input.commit { "finished" } else { "partial" }.into(),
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
        let (feed, feeds) = mpsc::unbounded_channel();
        let (outcomes, mut reported) = mpsc::unbounded_channel();
        let binding = w::AudioInput {
            device_id: "desktop".into(),
            generation: 1,
            diagnostic: true,
            ..Default::default()
        };
        let capture = tokio::spawn(stream(voice, binding, 1, feeds, outcomes));
        feed.send(Feed::Chunk {
            pcm: vec![0, 0],
            sample_rate: 24_000,
        })
        .expect("audio chunk");

        let mut state = State {
            utterance: 1,
            ..Default::default()
        };
        let (updates, mut displayed) = mpsc::channel(8);
        let partial = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await?
            .context("partial transcription")?;
        state.outcome(partial, &updates).await;
        assert_eq!(state.diagnostics.interim_text, "partial");
        assert!(
            matches!(displayed.try_recv()?, Update::Transcription { text, is_final: false, diagnostic: true } if text == "partial")
        );

        feed.send(Feed::Commit).expect("audio commit");
        let final_reply = tokio::time::timeout(Duration::from_secs(5), reported.recv())
            .await?
            .context("final transcription")?;
        assert!(final_reply.is_final);
        assert_eq!(final_reply.text, "finished");
        state.stop();
        state.outcome(final_reply, &updates).await;
        assert_eq!(state.diagnostics.stt_status, "待機中");
        tokio::time::timeout(Duration::from_secs(5), capture).await??;
        server.abort();
        Ok(())
    }
}
