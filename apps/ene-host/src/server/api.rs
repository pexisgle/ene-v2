// The service methods are `async fn`s, which name a more specific future than
// the trait's `impl Future`.
#![expect(
    refining_impl_trait,
    reason = "async fn handlers refine the trait's future"
)]

use super::auth;
use crate::{actor::Host, error::rpc, mcp::Mcp, store};
use anyhow::{Context, Result};
use axum::middleware;
use connectrpc::{
    ConnectError, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult,
    ServiceStream,
};
use ene_rpc as w;
use futures_util::StreamExt as _;
use std::{sync::Arc, time::Duration};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

pub(super) fn router(host: Host, guard: auth::Guard) -> axum::Router {
    let api = Arc::new(Api(host));
    let router = w::HostServiceExt::register(api.clone(), connectrpc::Router::new());
    let router = w::ChatServiceExt::register(api.clone(), router);
    let router = w::SettingsServiceExt::register(api.clone(), router);
    let router = w::DebugServiceExt::register(api.clone(), router);
    let router = w::VoiceServiceExt::register(api.clone(), router);
    let router = w::ClientServiceExt::register(api.clone(), router);
    let router = w::ProviderServiceExt::register(api, router);
    let router = router.with_route_limits(
        "/ene.host.v2.HostService/ImportCharacter",
        connectrpc::Limits::default()
            .with_max_request_body_size(48 * 1024 * 1024)
            .with_max_message_size(48 * 1024 * 1024),
    );
    axum::Router::new()
        .nest_service("/rpc", router.into_axum_router())
        .layer(middleware::from_fn_with_state(guard, auth::authenticate))
}

struct Api(Host);

impl Api {
    async fn run_job<T: Send + 'static>(
        &self,
        job: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let (reply, receive) = tokio::sync::oneshot::channel();
        self.0
            .call(move |actor| {
                Box::pin(async move {
                    actor.jobs.spawn(async move {
                        let _closed = reply.send(job.await);
                    });
                    Ok(())
                })
            })
            .await?;
        receive.await.context("host stopped during the job")?
    }

    async fn connection(
        &self,
        id: String,
    ) -> Result<(crate::model::Models, w::Connection), ConnectError> {
        self.0
            .call(move |actor| {
                Box::pin(async move { Ok((actor.models.clone(), actor.connection(&id).await?)) })
            })
            .await
            .map_err(rpc)
    }
}

/// Awaits a long-running job, or the host shutdown when it comes first: a model,
/// plugin or device call would otherwise outlive the graceful shutdown.
async fn guarded<T: Send>(
    host: &Host,
    job: impl Future<Output = Result<T>> + Send,
) -> Result<T, ConnectError> {
    tokio::select! {
        () = host.shutdown.cancelled() => Err(ConnectError::unavailable("host is stopped")),
        value = job => value.map_err(rpc),
    }
}

macro_rules! unary {
    ($method:ident, $input:ty, $output:ty, |$actor:ident, $request:ident| $body:expr) => {
        async fn $method(
            &self,
            _: RequestContext,
            request: ServiceRequest<'_, $input>,
        ) -> ServiceResult<$output> {
            let $request = request.to_owned_message();
            let value = self
                .0
                .call(move |$actor| Box::pin(async move { $body }))
                .await
                .map_err(rpc)?;
            Response::ok(value)
        }
    };
}

mod provider;
mod settings;

impl w::HostService for Api {
    unary!(delete_character, w::Id, w::Empty, |actor, req| actor
        .delete_record("character", req)
        .await);
    unary!(put_companion, w::Companion, w::Companion, |actor, req| {
        actor.put_companion(req).await
    });
    unary!(delete_companion, w::Id, w::Empty, |actor, req| actor
        .delete_record("companion", req)
        .await);
    async fn export_character(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ExportRequest>,
    ) -> ServiceResult<w::CharacterPackage> {
        let request = request.to_owned_message();
        let export = self
            .0
            .call(move |actor| {
                Box::pin(
                    async move { crate::character::prepare_character_export(actor, request).await },
                )
            })
            .await
            .map_err(rpc)?;
        Response::ok(guarded(&self.0, async move { Ok(export.finish().await) }).await?)
    }
    async fn get_avatar(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Id>,
    ) -> ServiceResult<w::Avatar> {
        let id = request.to_owned_message().id;
        let path = self
            .0
            .call(move |actor| {
                Box::pin(async move { crate::character::avatar_file(actor, &id).await })
            })
            .await
            .map_err(rpc)?;
        let data = guarded(&self.0, crate::character::read_avatar_file(path)).await?;
        Response::ok(w::Avatar {
            data,
            ..Default::default()
        })
    }
    async fn import_character(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::CharacterPackage>,
    ) -> ServiceResult<w::Character> {
        let request = request.to_owned_message();
        let avatars = self
            .0
            .call(|actor| Box::pin(async { Ok(actor.state.join("avatars")) }))
            .await
            .map_err(rpc)?;
        let import = guarded(&self.0, async move {
            tokio::task::spawn_blocking(move || {
                crate::character::CharacterImport::prepare(&avatars, request)
            })
            .await?
        })
        .await?;
        let value = self
            .0
            .call(move |actor| Box::pin(crate::character::import_character(actor, import)))
            .await
            .map_err(rpc)?;
        Response::ok(value)
    }
    async fn subscribe(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, w::Empty>,
    ) -> ServiceResult<ServiceStream<w::Event>> {
        let host = self.0.clone();
        let stream: ServiceStream<w::Event> = Box::pin(async_stream::try_stream! {
            // A subscriber that falls behind starts over from a fresh snapshot.
            'subscribe: loop {
                let (snapshot, mut events) = host
                    .call(|actor| Box::pin(actor.subscribe()))
                    .await
                    .map_err(rpc)?;
                yield snapshot;
                loop {
                    let event = tokio::select! {
                        () = host.shutdown.cancelled() => break 'subscribe,
                        event = events.recv() => event,
                    };
                    match event {
                        Ok(event) => yield event,
                        Err(RecvError::Lagged(_)) => continue 'subscribe,
                        Err(RecvError::Closed) => break 'subscribe,
                    }
                }
            }
        });
        Response::ok(stream)
    }
}

impl w::ChatService for Api {
    unary!(send, w::SendRequest, w::Receipt, |actor, req| actor
        .send(req)
        .await);
    unary!(answer, w::ApprovalAnswer, w::Empty, |actor, req| {
        crate::approval::answer(actor, req).await
    });
    unary!(get_history, w::HistoryRequest, w::History, |actor, req| {
        actor.history(req).await
    });
}

impl w::DebugService for Api {
    unary!(list_work, w::Empty, w::WorkList, |actor, _req| {
        let mut db = actor.db.acquire().await?;
        Ok(w::WorkList {
            items: store::list(&mut db, "work").await?,
            ..Default::default()
        })
    });
    unary!(get_mind, w::Id, w::Mind, |actor, req| crate::memory::mind(
        actor, &req.id
    )
    .await);
    unary!(put_mind, w::MindChange, w::Mind, |actor, req| {
        crate::memory::put_mind(actor, req).await
    });
    async fn search_memories(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::MemoryQuery>,
    ) -> ServiceResult<w::Memories> {
        let cancel = self.0.shutdown.child_token();
        let _cancel = cancel.clone().drop_guard();
        let memories = guarded(
            &self.0,
            self.0.search_memories(request.to_owned_message(), &cancel),
        )
        .await?;
        Response::ok(memories)
    }
    unary!(
        change_memory,
        w::MemoryChange,
        w::MemoryChangeResult,
        |actor, req| crate::memory::change_memory(actor, req).await
    );

    unary!(audit_history, w::AuditQuery, w::Audit, |actor, req| {
        Ok(w::Audit {
            items: store::audit_history(&actor.db, req.before, req.limit).await?,
            ..Default::default()
        })
    });
}

impl w::ClientService for Api {
    unary!(
        set_capability,
        w::CapabilityGrant,
        w::Device,
        |actor, req| crate::device::grants::set(actor, req).await
    );
    unary!(
        activate,
        w::ActivationRequest,
        w::Activation,
        |actor, req| crate::device::activate(actor, req).await
    );

    async fn connect(
        &self,
        _: RequestContext,
        mut requests: InboundStream<w::DeviceMessage>,
    ) -> ServiceResult<ServiceStream<w::HostMessage>> {
        use crate::device::{Connection, PING, SILENCE};
        let host = self.0.clone();
        let stream: ServiceStream<w::HostMessage> = Box::pin(async_stream::try_stream! {
            let (sender, mut outbox) = tokio::sync::mpsc::unbounded_channel();
            let mut connection = Connection::new(host.clone(), sender);
            let mut ping = tokio::time::interval(PING);
            let mut heard = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    () = host.shutdown.cancelled() => break,
                    // Silence, an error or the end all drop the device.
                    () = tokio::time::sleep_until(heard + SILENCE) => break,
                    message = requests.next() => {
                        let Some(Ok(message)) = message else { break };
                        heard = tokio::time::Instant::now();
                        if let Err(error) = connection.receive(message.to_owned_message()).await {
                            tracing::debug!(%error, "a device message was refused");
                        }
                    }
                    Some(message) = outbox.recv() => yield message,
                    _ = ping.tick() => yield w::HostMessage {
                        payload: Some(w::host_message::Payload::Ping(Box::default())),
                        ..Default::default()
                    },
                }
            }
        });
        Response::ok(stream)
    }
}

impl w::VoiceService for Api {
    unary!(speak, w::SpeakRequest, w::Empty, |actor, req| {
        crate::voice::speak(actor, req).await
    });

    async fn input(
        &self,
        _: RequestContext,
        mut requests: InboundStream<w::AudioInput>,
    ) -> ServiceResult<ServiceStream<w::Transcription>> {
        let host = self.0.clone();
        let stream: ServiceStream<w::Transcription> = Box::pin(async_stream::try_stream! {
            let mut session = SttSession::new(host.clone());
            loop {
                let event = next_event(&host, &mut requests, &mut session).await;
                for transcription in session.handle(event).await? {
                    yield transcription;
                }
                if session.finished {
                    break;
                }
            }
        });
        Response::ok(stream)
    }

    async fn output(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::AudioSubscription>,
    ) -> ServiceResult<ServiceStream<w::AudioOutput>> {
        let request = request.to_owned_message();
        let generation = request.generation;
        let device_id = request.device_id.clone();
        let host = self.0.clone();
        let mut rx = host
            .call(move |actor| {
                Box::pin(async move {
                    crate::device::require_device(actor, &request.device_id, generation)?;
                    Ok(actor.audio.subscribe())
                })
            })
            .await
            .map_err(rpc)?;
        let stream: ServiceStream<w::AudioOutput> = Box::pin(async_stream::try_stream! {
            while let Some(packet) = receive(&host, &mut rx).await? {
                if packet.device_id != device_id { continue; }
                let value = packet.output;
                if generation != 0 && value.generation != generation { continue; }
                if value.stop {
                    yield value;
                    continue;
                }
                // The route the actor publishes answers this without a job.
                if host.audio_route.borrow().device_active(&device_id, value.generation) {
                    yield value;
                }
            }
        });
        Response::ok(stream)
    }
}

/// The most audio one input stream may buffer, in bytes.
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
/// Speech that runs this long stops the companion before it is transcribed.
const INTERRUPT_AFTER: Duration = Duration::from_secs(1);

/// A transcription over the audio as it stood at a pause, with the bytes it
/// covered.
type Pass = (
    usize,
    CancellationToken,
    tokio::task::JoinHandle<Result<String>>,
);

/// One utterance's transcription state.
///
/// Audio is buffered as it arrives and every pause starts a pass of its own,
/// so a chunk - above all the end - is never held up behind a pass that is
/// still running. The model behind those passes is resolved once, at the start.
struct SttSession {
    host: Host,
    trace: Arc<parking_lot::Mutex<crate::voice::latency::TurnTrace>>,
    start: Option<(w::AudioStart, crate::voice::ResolvedStt)>,
    buffer: Vec<u8>,
    pass: Option<Pass>,
    /// What the last pass heard, the bytes it covered, and the draft it began.
    heard: Option<(usize, String, Option<crate::chat::Draft>)>,
    interrupted: bool,
    finished: bool,
    /// Holds back a voice that has not started on this device while the
    /// speaker talks.
    _listening: Option<crate::voice::Listening>,
}

impl SttSession {
    fn new(host: Host) -> Self {
        Self {
            host,
            trace: Arc::new(parking_lot::Mutex::new(
                crate::voice::latency::TurnTrace::new(),
            )),
            start: None,
            buffer: Vec::new(),
            pass: None,
            heard: None,
            interrupted: false,
            finished: false,
            _listening: None,
        }
    }

    /// Applies one event and answers the transcripts the client should see.
    async fn handle(&mut self, event: StreamEvent) -> Result<Vec<w::Transcription>, ConnectError> {
        use w::audio_input::Event;
        match event {
            // A stream that closes without `end` is dropped unheard.
            StreamEvent::Closed => {
                self.cancel_pass();
                self.finished = true;
                Ok(Vec::new())
            }
            StreamEvent::Chunk(Err(error)) => Err(error),
            StreamEvent::Chunk(Ok(chunk)) => match chunk.event {
                Some(Event::Start(start)) => self.begin(*start).await.map(|()| Vec::new()),
                Some(Event::Pcm(pcm)) => self.accept(&pcm).await.map(|()| Vec::new()),
                Some(Event::Pause(_)) => self.pause().map(|()| Vec::new()),
                Some(Event::End(_)) => {
                    self.finished = true;
                    self.end().await
                }
                None => Err(ConnectError::invalid_argument("audio event required")),
            },
            StreamEvent::Pass(result) => self.heard(result).await,
        }
    }

    /// Binds the utterance to its device and resolves the engine, which also
    /// warms the models the reply will need while the speaker talks.
    async fn begin(&mut self, start: w::AudioStart) -> Result<(), ConnectError> {
        if self.start.is_some() {
            return Err(ConnectError::invalid_argument("audio already started"));
        }
        if !(8000..=192_000).contains(&start.sample_rate) {
            return Err(ConnectError::invalid_argument("invalid sample rate"));
        }
        self.trace.lock().stream_started();
        let resolved =
            crate::voice::resolve_stt(&self.host, start.device_id.clone(), start.generation)
                .await
                .map_err(rpc)?;
        let push_to_talk = start.push_to_talk;
        self._listening = Some(
            crate::voice::Listening::start(&self.host, start.device_id.clone())
                .await
                .map_err(rpc)?,
        );
        self.start = Some((start, resolved));
        if push_to_talk {
            self.interrupt().await?;
        }
        Ok(())
    }

    fn started(&self) -> Result<&(w::AudioStart, crate::voice::ResolvedStt), ConnectError> {
        self.start
            .as_ref()
            .ok_or_else(|| ConnectError::invalid_argument("audio start required"))
    }

    /// Buffers audio, dropping a pass the speaker has since talked past, and
    /// stops the companion once the speaker has talked for a while.
    async fn accept(&mut self, pcm: &[u8]) -> Result<(), ConnectError> {
        let rate = self.started()?.0.sample_rate;
        if self.buffer.len() + pcm.len() > MAX_INPUT_BYTES {
            return Err(ConnectError::resource_exhausted("audio input too large"));
        }
        self.buffer.extend_from_slice(pcm);
        self.cancel_pass();
        let spoken = self.buffer.len() as u64 * 1_000 / (2 * u64::from(rate));
        if spoken >= INTERRUPT_AFTER.as_millis() as u64 {
            self.interrupt().await?;
        }
        Ok(())
    }

    /// Transcribes the audio so far, because the speaker paused.
    fn pause(&mut self) -> Result<(), ConnectError> {
        let (start, resolved) = self.started()?;
        let covered = self.buffer.len();
        let done = self.heard.as_ref().map(|(at, ..)| *at);
        let running = self.pass.as_ref().map(|(at, ..)| *at);
        if covered == 0 || done == Some(covered) || running == Some(covered) {
            return Ok(());
        }
        let (model, rate) = (resolved.model.clone(), start.sample_rate);
        self.cancel_pass();
        self.trace.lock().pass_started();
        let pcm = self.buffer.clone();
        let token = self.host.shutdown.child_token();
        let cancel = token.clone();
        let task =
            tokio::spawn(async move { crate::voice::transcribe(&model, rate, pcm, &cancel).await });
        self.pass = Some((covered, token, task));
        Ok(())
    }

    /// A finished pass answers with what it heard, stops the companion when it
    /// heard more than a backchannel, and drafts the reply.
    async fn heard(
        &mut self,
        result: Result<String>,
    ) -> Result<Vec<w::Transcription>, ConnectError> {
        let Some((covered, ..)) = self.pass.take() else {
            return Ok(Vec::new());
        };
        let text = match result {
            Ok(text) if ene_core::utterance::is_actionable_transcript(&text) => text,
            Ok(_) => return Ok(Vec::new()),
            Err(error) => {
                tracing::debug!(%error, "the transcript at a pause was skipped");
                return Ok(Vec::new());
            }
        };
        if !ene_core::utterance::is_backchannel(&text) {
            self.interrupt().await?;
        }
        let draft = self.draft(&text).await;
        let answer = w::Transcription {
            text: text.clone(),
            ..Default::default()
        };
        self.heard = Some((covered, text, draft));
        Ok(vec![answer])
    }

    /// Starts the draft the finished turn opens with, when one companion
    /// listens.
    async fn draft(&self, text: &str) -> Option<crate::chat::Draft> {
        let companions = &self.start.as_ref()?.1.companions;
        let [companion] = companions.as_slice() else {
            return None;
        };
        crate::chat::start_draft(&self.host, companion.clone(), text.to_owned())
            .await
            .inspect_err(|error| tracing::debug!(%error, "the draft was not started"))
            .ok()
    }

    /// The speaker finished: answers with the final transcript and hands it to
    /// the companions, unless it was only a backchannel while one was speaking
    /// or preparing a reply, which then goes on as it was.
    async fn end(&mut self) -> Result<Vec<w::Transcription>, ConnectError> {
        self.trace.lock().commit_received();
        let start = self.started()?.0.clone();
        let (text, hit, draft) = self.transcript().await?;
        self.trace.lock().stt_done(hit);
        if ene_core::utterance::is_backchannel(&text) && self.busy().await? {
            return Ok(vec![w::Transcription {
                text,
                is_final: true,
                ..Default::default()
            }]);
        }
        if ene_core::utterance::is_actionable_transcript(&text) {
            self.interrupt().await?;
        }
        let transcription = crate::voice::submit_voice_transcript(
            &self.host,
            (start.device_id, start.generation),
            text,
            Some(self.trace.clone()),
            draft,
        )
        .await
        .map_err(rpc)?;
        Ok(vec![transcription])
    }

    /// The final transcript, reusing the pass that already covers all of it.
    async fn transcript(
        &mut self,
    ) -> Result<(String, bool, Option<crate::chat::Draft>), ConnectError> {
        let covered = self.buffer.len();
        if let Some((at, text, draft)) = self.heard.take()
            && at == covered
        {
            return Ok((text, true, draft));
        }
        if let Some((at, _, task)) = self.pass.take()
            && at == covered
        {
            let text = task
                .await
                .map_err(|_| ConnectError::internal("the transcription stopped"))?
                .map_err(rpc)?;
            return Ok((text, true, None));
        }
        let (start, resolved) = self.started()?;
        let (model, rate) = (resolved.model.clone(), start.sample_rate);
        let pcm = std::mem::take(&mut self.buffer);
        let cancel = self.host.shutdown.child_token();
        let _guard = cancel.clone().drop_guard();
        let text = crate::voice::transcribe(&model, rate, pcm, &cancel)
            .await
            .map_err(rpc)?;
        Ok((text, false, None))
    }

    /// Stops the companion that is speaking on this device, once.
    async fn interrupt(&mut self) -> Result<(), ConnectError> {
        if std::mem::replace(&mut self.interrupted, true) {
            return Ok(());
        }
        let device = self.started()?.0.device_id.clone();
        self.host
            .call(move |actor| {
                Box::pin(async move {
                    if let Some(companion) = crate::voice::speaking_on(actor, &device) {
                        crate::voice::stop_speech(actor, &companion);
                    }
                    Ok(())
                })
            })
            .await
            .map_err(rpc)
    }

    /// Whether a companion on this device is speaking or preparing a reply.
    async fn busy(&self) -> Result<bool, ConnectError> {
        let device = self.started()?.0.device_id.clone();
        self.host
            .call(move |actor| Box::pin(async move { Ok(crate::voice::busy_on(actor, &device)) }))
            .await
            .map_err(rpc)
    }

    /// Stops the pass and drops what it heard, whose draft stops with it.
    fn cancel_pass(&mut self) {
        if let Some((_, cancel, _)) = self.pass.take() {
            cancel.cancel();
        }
        drop(self.heard.take());
    }
}

/// One thing the input stream produced: a client chunk or a finished pass.
enum StreamEvent {
    /// The client closed the stream, or the host is stopping.
    Closed,
    Chunk(Result<w::AudioInput, ConnectError>),
    Pass(Result<String>),
}

/// Waits for the next thing the stream produces.
///
/// A finished pass is one branch of the same select as the client's next chunk,
/// so a pass that is still running never delays a chunk.
async fn next_event(
    host: &Host,
    requests: &mut InboundStream<w::AudioInput>,
    session: &mut SttSession,
) -> StreamEvent {
    let running = session.pass.is_some();
    tokio::select! {
        () = host.shutdown.cancelled() => StreamEvent::Closed,
        item = requests.next() => match item {
            None => StreamEvent::Closed,
            Some(Ok(request)) => StreamEvent::Chunk(Ok(request.to_owned_message())),
            Some(Err(error)) => StreamEvent::Chunk(Err(error)),
        },
        result = await_pass(&mut session.pass), if running => StreamEvent::Pass(result),
    }
}

async fn await_pass(pass: &mut Option<Pass>) -> Result<String> {
    match pass {
        Some((_, _, handle)) => handle.await.context("the transcription stopped")?,
        None => std::future::pending().await,
    }
}

async fn receive<T: Clone>(
    host: &Host,
    receiver: &mut tokio::sync::broadcast::Receiver<T>,
) -> Result<Option<T>, ConnectError> {
    tokio::select! {
        () = host.shutdown.cancelled() => Ok(None),
        value = receiver.recv() => match value {
            Ok(value) => Ok(Some(value)),
            Err(RecvError::Closed) => Ok(None),
            Err(RecvError::Lagged(_)) => Err(ConnectError::unavailable("stream fell behind; reconnect")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::Actor;
    use ene_rpc::event::Payload;

    async fn test_server() -> Result<(String, impl Future<Output = Result<()>>)> {
        let (endpoint, _, shutdown) = test_host().await?;
        Ok((endpoint, shutdown))
    }

    async fn test_host() -> Result<(String, Host, impl Future<Output = Result<()>>)> {
        let state = tempfile::tempdir()?;
        // `server::run` creates the avatar directory before the actor starts.
        std::fs::create_dir(state.path().join("avatars"))?;
        let (host, actor) = Actor::start(state.path().to_owned()).await?;
        let (endpoint, server) = crate::server::test_endpoint(host.clone()).await?;
        Ok((endpoint, host.clone(), async move {
            host.shutdown.cancel();
            server.await??;
            actor.await?;
            drop(state);
            Ok(())
        }))
    }

    /// A VRM whose binary chunk makes it larger than the default request body.
    fn large_vrm(size: usize) -> Vec<u8> {
        let json = br#"{"extensions":{"VRMC_vrm":{"meta":{"name":"large"}}}}  "#;
        let total = 12 + 8 + json.len() + 8 + size;
        let word = |value: usize| u32::try_from(value).unwrap_or_default().to_le_bytes();
        let mut bytes = b"glTF\x02\x00\x00\x00".to_vec();
        bytes.extend_from_slice(&word(total));
        bytes.extend_from_slice(&word(json.len()));
        bytes.extend_from_slice(b"JSON");
        bytes.extend_from_slice(json);
        bytes.extend_from_slice(&word(size));
        bytes.extend_from_slice(b"BIN\0");
        bytes.resize(total, 0);
        bytes
    }

    #[tokio::test]
    async fn a_character_import_accepts_an_avatar_above_the_default_body_size() -> Result<()> {
        let (endpoint, shutdown) = test_server().await?;
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let client =
            w::HostServiceClient::new(http, config.with_default_max_message_size(48 * 1024 * 1024));
        let model = large_vrm(8 * 1024 * 1024);
        let character = client
            .import_character(w::CharacterPackage {
                version: 1,
                name: "fixture".into(),
                avatar: model.clone(),
                ..Default::default()
            })
            .await?
            .into_owned();
        assert_eq!(character.avatar.len(), 64);
        let avatar = client
            .get_avatar(w::Id {
                id: character.avatar.clone(),
                ..Default::default()
            })
            .await?
            .into_owned();
        assert_eq!(avatar.data, model);
        let unused = client
            .get_avatar(w::Id {
                id: "0".repeat(64),
                ..Default::default()
            })
            .await
            .expect_err("an unused ID reads nothing");
        assert_eq!(unused.code, connectrpc::ErrorCode::NotFound);
        // The fixture grants no redistribution: it is shown, but never exported.
        let mut subscription = client.subscribe(w::Empty::default()).await?;
        let Some(first) = subscription.message::<w::Event>().await? else {
            anyhow::bail!("missing first snapshot");
        };
        let Some(Payload::Snapshot(snapshot)) = first.to_owned_message().payload else {
            anyhow::bail!("wrong initial event kind");
        };
        drop(subscription);
        let mut companion = snapshot.companions[0].clone();
        companion.avatar = character.avatar;
        client.put_companion(companion.clone()).await?;
        let exported = client
            .export_character(w::ExportRequest {
                companion_id: companion.id,
                avatar: true,
                ..Default::default()
            })
            .await?
            .into_owned();
        assert_eq!(exported.avatar.len(), 0, "the avatar is left out");
        assert_eq!(exported.warnings.len(), 1);
        shutdown.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_call_carries_a_reason_the_client_can_read() -> Result<()> {
        let (endpoint, shutdown) = test_server().await?;
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let client = w::HostServiceClient::new(http, config);
        let refused = client
            .put_companion(w::Companion {
                id: "ene".into(),
                ..Default::default()
            })
            .await
            .expect_err("a companion needs a name");
        assert_eq!(refused.code, connectrpc::ErrorCode::InvalidArgument);
        assert_eq!(w::error_reason(&refused), w::ErrorReason::NameRequired);
        let plain = client
            .get_avatar(w::Id::default())
            .await
            .expect_err("no avatar has an empty ID");
        assert_eq!(w::error_reason(&plain), w::ErrorReason::Unspecified);
        shutdown.await?;
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_h2c_clients_receive_an_initial_snapshot() -> Result<()> {
        let (endpoint, shutdown) = test_server().await?;
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let client = w::HostServiceClient::new(http, config);
        let mut stream = client.subscribe(w::Empty::default()).await?;
        let Some(first) = stream.message::<w::Event>().await? else {
            anyhow::bail!("missing first snapshot");
        };
        let Some(Payload::Snapshot(snapshot)) = first.to_owned_message().payload else {
            anyhow::bail!("wrong initial event kind");
        };
        assert_eq!(snapshot.companions[0].id, "ene");
        let (http, config) = w::connect(&endpoint, "wrong-token")?;
        let error = w::HostServiceClient::new(http, config)
            .delete_companion(w::Id::default())
            .await
            .expect_err("a wrong token must be rejected");
        assert_eq!(error.code, connectrpc::ErrorCode::Unauthenticated);
        drop(stream);
        shutdown.await?;
        Ok(())
    }

    type Clients = w::ClientServiceClient<connectrpc::client::HttpClient>;

    fn device_message(payload: w::device_message::Payload) -> w::DeviceMessage {
        w::DeviceMessage {
            payload: Some(payload),
            ..Default::default()
        }
    }

    /// Opens a device stream the way a client does: hello, then a ping well
    /// within the silence limit. With `ping` off the device goes quiet, like
    /// a laptop that slept with its connection still open.
    async fn device(
        clients: &Clients,
        id: &str,
        ping: bool,
    ) -> Result<tokio::task::JoinHandle<bool>> {
        let (mut send, mut receive) = clients.connect().await?.into_split();
        send.send(device_message(w::device_message::Payload::Hello(Box::new(
            w::DeviceHello {
                id: id.into(),
                label: id.into(),
                ..Default::default()
            },
        ))))
        .await?;
        Ok(tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(300));
            loop {
                tokio::select! {
                    _ = tick.tick(), if ping => {
                        let ping = device_message(w::device_message::Payload::Ping(Box::default()));
                        if send.send(ping).await.is_err() {
                            return false;
                        }
                    }
                    message = receive.message::<w::HostMessage>() => {
                        // The end of the host's stream is how a client learns it lost the host.
                        if !matches!(message, Ok(Some(_))) {
                            return true;
                        }
                    }
                }
            }
        }))
    }

    /// Waits until the host holds `id` with a live link, or without one.
    async fn linked(host: &Host, id: &str, connected: bool) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let id = id.to_owned();
            let now = host
                .call(move |actor| {
                    Box::pin(async move {
                        Ok(actor
                            .devices
                            .get(&ene_core::id::ClientId::try_from(id)?)
                            .is_some_and(crate::device::Device::connected))
                    })
                })
                .await?;
            if now == connected {
                return Ok(());
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "the link never became {connected}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn the_host_notices_a_dropped_or_silent_device_and_the_device_notices_the_host()
    -> Result<()> {
        let (endpoint, host, shutdown) = test_host().await?;
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let clients = Clients::new(http, config);
        // A closed connection is noticed at once.
        let link = device(&clients, "laptop", true).await?;
        linked(&host, "laptop", true).await?;
        link.abort();
        linked(&host, "laptop", false).await?;
        // A connection that stays open but says nothing, as after a sleep,
        // is noticed once the silence runs out.
        let quiet = device(&clients, "laptop", false).await?;
        linked(&host, "laptop", true).await?;
        linked(&host, "laptop", false).await?;
        assert!(quiet.await?, "the device must see its stream end");
        // A device that keeps pinging stays linked past the silence limit.
        let live = device(&clients, "laptop", true).await?;
        linked(&host, "laptop", true).await?;
        tokio::time::sleep(crate::device::SILENCE * 2).await;
        linked(&host, "laptop", true).await?;
        // A stopping host ends the stream, which is how the device learns.
        shutdown.await?;
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), live).await??,
            "the device must see its stream end"
        );
        Ok(())
    }

    #[tokio::test]
    async fn switching_active_device_delivers_audio_stop_to_previous_subscriber() -> Result<()> {
        let (endpoint, host, shutdown) = test_host().await?;
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let clients = Clients::new(http.clone(), config.clone());
        let voice = w::VoiceServiceClient::new(http, config);
        let mut links = Vec::new();
        for dev in ["dev-a", "dev-b"] {
            links.push(device(&clients, dev, true).await?);
            linked(&host, dev, true).await?;
        }
        let active_a = clients
            .activate(w::ActivationRequest {
                device_id: "dev-a".into(),
                companion_id: "ene".into(),
                ..Default::default()
            })
            .await?
            .into_owned();
        let mut output_a = voice
            .output(w::AudioSubscription {
                device_id: "dev-a".into(),
                generation: active_a.generation,
                ..Default::default()
            })
            .await?;
        clients
            .activate(w::ActivationRequest {
                device_id: "dev-b".into(),
                companion_id: "ene".into(),
                ..Default::default()
            })
            .await?;
        let received = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            output_a.message::<w::AudioOutput>(),
        )
        .await??
        .expect("dev-a must receive stop frame on active device switch")
        .to_owned_message();
        assert!(received.stop);
        assert_eq!(received.companion_id, "ene");
        assert_eq!(received.generation, active_a.generation);
        drop(output_a);
        links.iter().for_each(tokio::task::JoinHandle::abort);
        shutdown.await?;
        Ok(())
    }
}
