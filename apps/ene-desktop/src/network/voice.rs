//! Streaming speech-to-text: one `VoiceService/Input` stream per utterance.

use super::{Clients, Update};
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
    text: String,
    is_final: bool,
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
            VoiceEvent::Segment(segment) => self.segment(segment, sources),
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
            clients,
            sources.device.clone(),
            generation,
            diagnostic,
            feeds,
            sources.outcomes.clone(),
        ));
    }

    fn stop(&mut self) {
        self.feed = None;
        self.diagnostics.interim_text.clear();
        if self.diagnostics.stt_status != "認識中" {
            self.diagnostics.stt_status = "待機中".into();
        }
    }

    async fn outcome(&mut self, outcome: Outcome, updates: &mpsc::Sender<Update>) {
        if outcome.is_final {
            self.diagnostics.stt_status = "認識完了".into();
            self.diagnostics.interim_text.clear();
            self.diagnostics.remember(outcome.text.clone());
        } else if !outcome.text.trim().is_empty() {
            self.diagnostics.stt_status = "認識中（途中）".into();
            self.diagnostics.interim_text.clone_from(&outcome.text);
        }
        let diagnostic = self.diagnostic;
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

/// Opens the host stream, feeds it, then collects every transcription.
async fn stream(
    clients: Clients,
    device: String,
    generation: u64,
    diagnostic: bool,
    mut feeds: mpsc::UnboundedReceiver<Feed>,
    outcomes: mpsc::UnboundedSender<Outcome>,
) {
    let Ok(mut stream) = clients.voice.input().await else {
        return;
    };
    if !diagnostic {
        let interrupt = super::w::AudioInput {
            device_id: device.clone(),
            generation,
            interrupt: true,
            ..Default::default()
        };
        if stream.send(interrupt).await.is_err() {
            return;
        }
    }
    let mut rate = 0;
    while let Some(feed) = feeds.recv().await {
        match feed {
            Feed::Chunk { pcm, sample_rate } => {
                rate = sample_rate;
                let chunk = super::w::AudioInput {
                    device_id: device.clone(),
                    generation,
                    sample_rate,
                    pcm,
                    diagnostic,
                    ..Default::default()
                };
                if stream.send(chunk).await.is_err() {
                    return;
                }
            }
            Feed::Commit => {
                let commit = super::w::AudioInput {
                    device_id: device.clone(),
                    generation,
                    sample_rate: rate,
                    commit: true,
                    diagnostic,
                    request_key: super::id(),
                    ..Default::default()
                };
                if let Err(error) = stream.send(commit).await {
                    tracing::debug!(%error, "the speech commit was rejected");
                    return;
                }
                stream.close_send();
                while let Ok(Some(transcription)) =
                    stream.message::<super::w::Transcription>().await
                {
                    let message = transcription.to_owned_message();
                    let outcome = Outcome {
                        text: message.text,
                        is_final: message.is_final,
                    };
                    if outcomes.send(outcome).is_err() {
                        return;
                    }
                }
                return;
            }
        }
    }
}
