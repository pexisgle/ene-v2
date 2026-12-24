//! The voice streams: one `VoiceService/Input` per utterance, and the replies.

use super::{Clients, Update, id};
use crate::{
    preferences::Preferences,
    sound::{Hold, Recognition, Segment, Speaker, VoiceEvent, VoiceStatus},
    state,
};
use anyhow::Result;
use connectrpc::client::HttpClient;
use ene_rpc::{
    self as w,
    audio_input::Event,
    audio_output,
    pcm::{VOICE_RATE, WIRE_RATE, resample_pcm16_mono},
};
use std::time::Duration;
use tokio::sync::{
    mpsc::{self, error::TrySendError},
    watch,
};

type Host = w::VoiceServiceClient<HttpClient>;

/// The audio chunks an utterance may buffer until the host catches up: 10 s, so
/// a slow recognizer delays the interim text instead of losing the utterance.
const FEED_CAPACITY: usize = 640;

/// How long to wait before a reply stream that ended is opened again.
const REOPEN: Duration = Duration::from_millis(500);

/// What the host says about an utterance before its stream ends.
enum Reply {
    /// What it has recognized so far.
    Interim(String),
    Failed(&'static str),
}

/// An utterance on its way to the host, on a stream of its own.
///
/// The host recognizes an utterance that was sent to its end, even once the
/// next one has begun, and forgets one whose feed closes before that.
struct Upload {
    /// Open until the speaker is done.
    feed: Option<mpsc::Sender<Event>>,
    replies: mpsc::UnboundedReceiver<Reply>,
}

enum Utterance {
    /// A microphone test, which is played back once it ends.
    Test(Vec<u8>),
    Upload(Upload),
}

/// Sends what the microphone hears to the host, and tells the window about it.
pub(super) struct Worker {
    /// The host to speak to, while connected.
    link: watch::Receiver<Option<Clients>>,
    activations: watch::Receiver<Vec<w::Activation>>,
    device: String,
    speaker: Speaker,
    updates: mpsc::Sender<Update>,
    utterance: Option<Utterance>,
    status: VoiceStatus,
    /// What the windows see of it.
    shown: watch::Sender<VoiceStatus>,
}

impl Worker {
    pub(super) fn new(
        link: watch::Receiver<Option<Clients>>,
        activations: watch::Receiver<Vec<w::Activation>>,
        device: String,
        speaker: Speaker,
        updates: mpsc::Sender<Update>,
        shown: watch::Sender<VoiceStatus>,
    ) -> Self {
        Self {
            link,
            activations,
            device,
            speaker,
            updates,
            utterance: None,
            status: VoiceStatus::default(),
            shown,
        }
    }

    pub(super) async fn run(mut self, mut events: mpsc::UnboundedReceiver<VoiceEvent>) {
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Some(event) => self.event(event),
                    None => return,
                },
                reply = next_reply(&mut self.utterance) => self.reply(reply),
            }
            state::set(&self.shown, self.status.clone());
        }
    }

    fn event(&mut self, event: VoiceEvent) {
        match event {
            VoiceEvent::Hearing(now) => {
                let failed = now.failure.is_some() && self.status.hearing.failure.is_none();
                self.status.hearing = now;
                if failed {
                    let notice = "マイクを使えません。接続と設定を確認してください。";
                    let _full = self.updates.try_send(Update::Notice(notice.into()));
                }
            }
            VoiceEvent::Segment(segment) => self.segment(segment),
        }
    }

    fn segment(&mut self, segment: Segment) {
        match segment {
            Segment::Start { held } => self.start(held),
            Segment::Chunk { pcm } => match &mut self.utterance {
                Some(Utterance::Test(recording)) => recording.extend(pcm),
                _ => self.feed(Event::Pcm(pcm)),
            },
            Segment::Pause => self.feed(Event::Pause(Box::default())),
            Segment::Commit => self.commit(),
            Segment::Cancel => self.finish(Recognition::Idle),
        }
    }

    fn start(&mut self, held: Option<Hold>) {
        self.finish(Recognition::Idle);
        if held == Some(Hold::Test) {
            self.utterance = Some(Utterance::Test(Vec::new()));
            self.status.recognition = Recognition::Recording;
            return;
        }
        match self.upload(held == Some(Hold::Talk)) {
            Ok(upload) => {
                // The host decides whether the reply stops; until then it only
                // steps back.
                self.speaker.duck(true);
                self.utterance = Some(Utterance::Upload(upload));
                self.status.recognition = Recognition::Sending;
            }
            Err(reason) => self.status.recognition = Recognition::Failed(reason),
        }
    }

    fn upload(&self, push_to_talk: bool) -> Result<Upload, &'static str> {
        let host = self.link.borrow().as_ref().map(|link| link.voice.clone());
        let host = host.ok_or("ホストに接続していません")?;
        let activations = self.activations.borrow();
        if !activations
            .iter()
            .any(|active| active.device_id == self.device)
        {
            return Err("この端末にコンパニオンがいません");
        }
        let start = w::AudioStart {
            device_id: self.device.clone(),
            sample_rate: VOICE_RATE,
            push_to_talk,
            ..Default::default()
        };
        let (feed, feeds) = mpsc::channel(FEED_CAPACITY);
        let (answers, replies) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            if let Err(reason) = stream(host, start, feeds, &answers).await {
                let _superseded = answers.send(Reply::Failed(reason));
            }
        });
        Ok(Upload {
            feed: Some(feed),
            replies,
        })
    }

    fn feed(&mut self, event: Event) {
        // A stream that broke says so itself, in its replies.
        if let Some(Utterance::Upload(upload)) = &self.utterance
            && let Some(feed) = &upload.feed
            && let Err(TrySendError::Full(_)) = feed.try_send(event)
        {
            self.finish(Recognition::Failed("音声の送信が間に合いませんでした"));
        }
    }

    fn commit(&mut self) {
        self.feed(Event::End(Box::default()));
        match &mut self.utterance {
            Some(Utterance::Upload(upload)) => {
                upload.feed = None;
                self.status.recognition = Recognition::Recognizing;
            }
            Some(Utterance::Test(recording)) => {
                let recording = std::mem::take(recording);
                let ended = self.play_back(&recording).map_or_else(
                    |error| {
                        tracing::warn!(%error, "the microphone test cannot be played");
                        Recognition::Failed("録音を再生できませんでした")
                    },
                    |()| Recognition::Idle,
                );
                self.finish(ended);
            }
            None => {}
        }
    }

    /// Plays what the microphone test recorded, as a reply is played.
    fn play_back(&self, recording: &[u8]) -> Result<()> {
        let utterance = id();
        let chunk = w::AudioChunk {
            pcm: resample_pcm16_mono(recording, VOICE_RATE, WIRE_RATE)?,
            ..Default::default()
        };
        for event in [chunk.into(), audio_output::Event::End(Box::default())] {
            self.speaker.take(w::AudioOutput {
                utterance_id: utterance.clone(),
                event: Some(event),
                ..Default::default()
            })?;
        }
        Ok(())
    }

    fn reply(&mut self, reply: Option<Reply>) {
        match reply {
            Some(Reply::Interim(text)) => self.status.interim = text,
            Some(Reply::Failed(reason)) => self.finish(Recognition::Failed(reason)),
            None => self.finish(Recognition::Idle),
        }
    }

    /// Lets go of the utterance, and the reply plays on at its own volume.
    fn finish(&mut self, recognition: Recognition) {
        self.utterance = None;
        self.status.recognition = recognition;
        self.status.interim.clear();
        self.speaker.duck(false);
    }
}

/// What the host says next about the utterance, `None` once it is done with it.
async fn next_reply(utterance: &mut Option<Utterance>) -> Option<Reply> {
    match utterance {
        Some(Utterance::Upload(upload)) => upload.replies.recv().await,
        _ => std::future::pending().await,
    }
}

/// Sends one utterance and reads what the host recognizes, at the same time.
async fn stream(
    host: Host,
    start: w::AudioStart,
    mut feeds: mpsc::Receiver<Event>,
    replies: &mpsc::UnboundedSender<Reply>,
) -> Result<(), &'static str> {
    let stream = host.input().await.map_err(|error| {
        tracing::debug!(%error, "the voice stream could not be opened");
        "音声を送信できませんでした"
    })?;
    let (mut send, mut receive) = stream.into_split();
    // Answers whether the utterance was sent to its end.
    let sending = async move {
        let mut event = Event::from(start);
        loop {
            let end = matches!(event, Event::End(_));
            let input = w::AudioInput {
                event: Some(event),
                ..Default::default()
            };
            send.send(input).await.map_err(|error| {
                tracing::debug!(%error, "the voice input was rejected");
                "音声を送信できませんでした"
            })?;
            if end {
                send.close_send();
                return Ok::<_, &'static str>(true);
            }
            match feeds.recv().await {
                Some(next) => event = next,
                None => return Ok(false),
            }
        }
    };
    let receiving = async {
        loop {
            let message = receive
                .message::<w::Transcription>()
                .await
                .map_err(|error| {
                    tracing::debug!(%error, "the speech stream failed");
                    "音声認識に失敗しました"
                })?;
            let Some(transcription) = message else {
                return Ok(());
            };
            let transcription = transcription.to_owned_message();
            if !transcription.is_final && !transcription.text.trim().is_empty() {
                let _superseded = replies.send(Reply::Interim(transcription.text));
            }
        }
    };
    tokio::pin!(receiving);
    tokio::select! {
        received = &mut receiving => received,
        sent = sending => if sent? { receiving.await } else { Ok(()) },
    }
}

/// Plays what the companions on this device say, while they are read aloud.
pub(super) async fn play(
    host: Host,
    device: String,
    mut preferences: watch::Receiver<Preferences>,
    speaker: Speaker,
    updates: mpsc::Sender<Update>,
) {
    loop {
        let on = preferences.borrow_and_update().speaker;
        if on && let Err(error) = speaker.warm() {
            // The first reply tries again, and says so if it fails too.
            tracing::debug!(%error, "the speaker is not ready");
        }
        let changed = tokio::select! {
            changed = preferences.wait_for(|now| now.speaker != on) => changed.map(drop),
            () = listen(&host, &device, &speaker, &updates), if on => Ok(()),
        };
        speaker.interrupt();
        if changed.is_err() {
            return;
        }
    }
}

/// Plays one stream of replies until it breaks, and a moment longer so the next
/// attempt does not follow at once.
async fn listen(host: &Host, device: &str, speaker: &Speaker, updates: &mpsc::Sender<Update>) {
    let subscription = w::AudioSubscription {
        device_id: device.into(),
        ..Default::default()
    };
    let played = async {
        let mut stream = host.output(subscription).await?;
        while let Some(message) = stream.message::<w::AudioOutput>().await? {
            if let Err(error) = speaker.take(message.to_owned_message()) {
                tracing::warn!(%error, "a reply cannot be played");
                let notice = "音声出力を開けません。".into();
                let _full = updates.try_send(Update::Notice(notice));
            }
        }
        Ok::<_, connectrpc::ConnectError>(())
    };
    if let Err(error) = played.await {
        tracing::debug!(%error, "the reply stream broke");
    }
    tokio::time::sleep(REOPEN).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::{Ears, Hearing};
    use anyhow::Context as _;
    use connectrpc::{Response, Router, ServiceStream, bidi_streaming_handler_fn};
    use futures_util::StreamExt as _;
    use tokio_util::task::AbortOnDropHandle;

    /// The utterances the host was sent to their end, as the bytes of each.
    type Recognized = mpsc::UnboundedReceiver<Vec<u8>>;

    /// A host that hears `partial` at once, and takes a moment to recognize an
    /// utterance after its end.
    async fn host() -> Result<(Clients, Recognized, AbortOnDropHandle<()>)> {
        let (recognized, utterances) = mpsc::unbounded_channel();
        let router = Router::new().route_bidi_stream(
            "ene.host.v2.VoiceService",
            "Input",
            bidi_streaming_handler_fn(move |_, mut requests: ServiceStream<w::AudioInput>| {
                let recognized = recognized.clone();
                async move {
                    let finished = async move {
                        let mut heard = Vec::new();
                        while let Some(input) = requests.next().await {
                            match input?.event {
                                Some(Event::Pcm(pcm)) => heard.extend(pcm),
                                Some(Event::End(_)) => {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                    let _closed = recognized.send(std::mem::take(&mut heard));
                                }
                                _ => {}
                            }
                        }
                        Ok(w::Transcription {
                            is_final: true,
                            ..Default::default()
                        })
                    };
                    let partial = w::Transcription {
                        text: "partial".into(),
                        ..Default::default()
                    };
                    let replies: ServiceStream<w::Transcription> = Box::pin(
                        futures_util::stream::iter([Ok(partial)])
                            .chain(futures_util::stream::once(finished)),
                    );
                    Response::ok(replies)
                }
            }),
        );
        let (clients, server) = crate::network::testing::host(router).await?;
        Ok((clients, utterances, server))
    }

    /// The worker, and what a window would send it and see of it.
    struct Bench {
        events: mpsc::UnboundedSender<VoiceEvent>,
        shown: watch::Receiver<VoiceStatus>,
        notices: mpsc::Receiver<Update>,
        _worker: AbortOnDropHandle<()>,
        /// The worker's view of the host, which must stay open.
        _host: (
            watch::Sender<Option<Clients>>,
            watch::Sender<Vec<w::Activation>>,
        ),
    }

    impl Bench {
        fn new(host: Option<Clients>) -> Self {
            let (host, connected) = watch::channel(host);
            let (activations, active) = watch::channel(vec![w::Activation {
                device_id: "desktop".into(),
                generation: 1,
                ..Default::default()
            }]);
            let (status, shown) = watch::channel(VoiceStatus::default());
            let (updates, notices) = mpsc::channel(4);
            let speaker = Speaker::new(Ears::deaf());
            let device = "desktop".into();
            let worker = Worker::new(connected, active, device, speaker, updates, status);
            let (events, heard) = mpsc::unbounded_channel();
            let running = tokio::spawn(worker.run(heard));
            Self {
                events,
                shown,
                notices,
                _worker: AbortOnDropHandle::new(running),
                _host: (host, activations),
            }
        }

        fn hear(&self, segments: impl IntoIterator<Item = Segment>) {
            for segment in segments {
                self.tell(VoiceEvent::Segment(segment));
            }
        }

        fn tell(&self, event: VoiceEvent) {
            self.events.send(event).ok();
        }

        /// Waits until the window is shown a status that `matches`.
        async fn shows(&mut self, matches: impl FnMut(&VoiceStatus) -> bool) -> Result<()> {
            let shown = self.shown.wait_for(matches);
            tokio::time::timeout(Duration::from_secs(5), shown).await??;
            Ok(())
        }
    }

    const START: Segment = Segment::Start { held: None };

    fn chunk(byte: u8) -> Segment {
        Segment::Chunk { pcm: vec![byte; 2] }
    }

    #[tokio::test]
    async fn the_window_sees_what_is_recognized_before_the_end() -> Result<()> {
        let (clients, mut recognized, _server) = host().await?;
        let mut bench = Bench::new(Some(clients));
        bench.hear([START, chunk(1), Segment::Pause]);
        bench.shows(|status| status.interim == "partial").await?;
        bench.hear([Segment::Commit]);
        bench
            .shows(|status| status.recognition == Recognition::Recognizing)
            .await?;
        bench
            .shows(|status| status.recognition == Recognition::Idle && status.interim.is_empty())
            .await?;
        assert_eq!(recognized.recv().await.context("utterance")?, [1, 1]);
        Ok(())
    }

    /// Someone who goes on talking must not lose the sentence before.
    #[tokio::test]
    async fn an_utterance_is_recognized_even_once_the_next_one_begins() -> Result<()> {
        let (clients, mut recognized, _server) = host().await?;
        let bench = Bench::new(Some(clients));
        bench.hear([START, chunk(1), Segment::Commit]);
        bench.hear([START, chunk(2), Segment::Commit]);
        let mut utterances = [
            recognized.recv().await.context("first")?,
            recognized.recv().await.context("second")?,
        ];
        utterances.sort();
        assert_eq!(utterances, [[1, 1], [2, 2]]);
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_utterance_is_never_recognized() -> Result<()> {
        let (clients, mut recognized, _server) = host().await?;
        let bench = Bench::new(Some(clients));
        bench.hear([START, chunk(1), Segment::Cancel]);
        bench.hear([START, chunk(2), Segment::Commit]);
        assert_eq!(recognized.recv().await.context("second")?, [2, 2]);
        assert!(recognized.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn an_utterance_nobody_hears_says_why() -> Result<()> {
        let failed = |status: &VoiceStatus| matches!(status.recognition, Recognition::Failed(_));
        let mut offline = Bench::new(None);
        offline.hear([START]);
        offline.shows(failed).await?;

        let (gone, _, server) = host().await?;
        drop(server);
        let mut refused = Bench::new(Some(gone));
        refused.hear([START]);
        refused.shows(failed).await
    }

    #[tokio::test]
    async fn a_microphone_that_fails_says_so_once() -> Result<()> {
        let mut bench = Bench::new(None);
        for level in 1..=2 {
            bench.tell(VoiceEvent::Hearing(Hearing {
                failure: Some("unplugged".into()),
                level,
                ..Hearing::default()
            }));
        }
        bench.shows(|status| status.hearing.level == 2).await?;
        assert!(matches!(bench.notices.try_recv(), Ok(Update::Notice(_))));
        assert!(bench.notices.try_recv().is_err());
        Ok(())
    }
}
