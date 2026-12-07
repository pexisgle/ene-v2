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
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

pub(super) fn router(host: Host, guard: auth::Guard) -> axum::Router {
    let api = Arc::new(Api(host));
    let router = w::HostServiceExt::register(api.clone(), connectrpc::Router::new());
    let router = w::ChatServiceExt::register(api.clone(), router);
    let router = w::SettingsServiceExt::register(api.clone(), router);
    let router = w::WorkServiceExt::register(api.clone(), router);
    let router = w::VoiceServiceExt::register(api.clone(), router);
    let router = w::ClientServiceExt::register(api.clone(), router);
    let router = w::LocalRuntimeServiceExt::register(api, router);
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

mod local;
mod settings;

impl w::HostService for Api {
    unary!(get_snapshot, w::Empty, w::Snapshot, |actor, _req| actor
        .snapshot()
        .await);
    unary!(
        put_character,
        w::CharacterChange,
        w::Character,
        |actor, req| actor.put_character(req).await
    );
    unary!(
        delete_character,
        w::DeleteRequest,
        w::Empty,
        |actor, req| actor.delete_record("character", req).await
    );
    unary!(
        put_companion,
        w::CompanionChange,
        w::Companion,
        |actor, req| actor.put_companion(req).await
    );
    unary!(
        delete_companion,
        w::DeleteRequest,
        w::Empty,
        |actor, req| actor.delete_record("companion", req).await
    );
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
    async fn import_character(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ImportRequest>,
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

    async fn preview(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::PreviewRequest>,
    ) -> ServiceResult<w::Text> {
        let request = request.to_owned_message();
        let profile = request
            .profile
            .into_option()
            .ok_or_else(|| ConnectError::invalid_argument("profile required"))?;
        crate::configuration::validate_profile(&profile).map_err(rpc)?;
        if request.input.trim().is_empty() || request.input.len() > 4096 {
            return Err(ConnectError::invalid_argument("invalid preview input"));
        }
        let selection = request
            .model
            .into_option()
            .ok_or_else(|| ConnectError::invalid_argument("model required"))?;
        let (models, connection) = self.connection(selection.connection_id.clone()).await?;
        let model = guarded(&self.0, models.model(selection, connection)).await?;
        let system = format!(
            "Reply once using the following fictional character profile.\n{}",
            crate::character::persona(profile).prompt()
        );
        let text = guarded(&self.0, model.text(&system, &request.input)).await?;
        Response::ok(w::Text {
            text,
            ..Default::default()
        })
    }

    async fn subscribe(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::SubscribeRequest>,
    ) -> ServiceResult<ServiceStream<w::Event>> {
        let after = request.to_owned_message().after.into_option();
        let host = self.0.clone();
        let (initial, mut events) = host
            .call(move |actor| Box::pin(async move { actor.subscribe_since(after).await }))
            .await
            .map_err(rpc)?;
        let stream: ServiceStream<w::Event> = Box::pin(async_stream::try_stream! {
            for event in initial {
                yield event;
            }
            loop {
                let event = tokio::select! {
                    () = host.shutdown.cancelled() => break,
                    event = events.recv() => event,
                };
                match event {
                    Ok(event) => yield event,
                    Err(RecvError::Lagged(_)) => {
                        let (initial, fresh) = host
                            .call(|actor| Box::pin(actor.subscribe_since(None)))
                            .await
                            .map_err(rpc)?;
                        events = fresh;
                        for event in initial {
                            yield event;
                        }
                    }
                    Err(RecvError::Closed) => break,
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
    unary!(stop, w::StopRequest, w::Empty, |actor, req| actor
        .stop_chat(req)
        .await);
    unary!(get_history, w::HistoryRequest, w::History, |actor, req| {
        actor.history(req).await
    });
}

impl w::WorkService for Api {
    unary!(list, w::Empty, w::WorkList, |actor, _req| {
        let mut db = actor.db.acquire().await?;
        Ok(w::WorkList {
            items: store::list(&mut db, "work").await?,
            ..Default::default()
        })
    });
    unary!(send, w::WorkInput, w::Receipt, |actor, req| actor
        .send_work(req)
        .await);
    unary!(stop, w::StopRequest, w::Empty, |actor, req| actor
        .end_work(req, false)
        .await);
    unary!(close, w::StopRequest, w::Empty, |actor, req| actor
        .end_work(req, true)
        .await);
}

impl w::ClientService for Api {
    unary!(
        set_capabilities,
        w::DeviceCapabilityChange,
        w::Device,
        |actor, req| crate::device::grants::set(actor, req).await
    );
    unary!(register_device, w::DeviceChange, w::Device, |actor, req| {
        crate::device::register_device(actor, req).await
    });
    unary!(
        activate,
        w::ActivationRequest,
        w::Activation,
        |actor, req| crate::device::activate(actor, req).await
    );
    unary!(report_perception, w::Perception, w::Empty, |actor, req| {
        crate::device::perception::perception(actor, req).await
    });
    unary!(claim, w::DeviceClaim, w::DeviceOperation, |actor, req| {
        crate::device::claim_device(actor, &req)
    });
    unary!(complete, w::DeviceResult, w::Empty, |actor, req| {
        crate::device::complete_device(actor, req)
    });

    async fn operations(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::AudioSubscription>,
    ) -> ServiceResult<ServiceStream<w::DeviceOperation>> {
        let request = request.to_owned_message();
        let host = self.0.clone();
        let (pending, mut rx) = host
            .call(move |actor| {
                Box::pin(async move {
                    crate::device::subscribe_operations(
                        actor,
                        request.device_id,
                        request.generation,
                    )
                })
            })
            .await
            .map_err(rpc)?;
        let stream: ServiceStream<w::DeviceOperation> = Box::pin(async_stream::try_stream! {
            for value in pending { yield value; }
            while let Some(value) = receive(&host, &mut rx).await? {
                yield value;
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

/// Decides when an interim transcript is worth asking for.
///
/// A pass needs at least this much freshly captured audio, and passes are
/// spaced so a long utterance does not flood the transcription engine.
const INTERIM_AUDIO_MILLIS: u32 = 800;
const INTERIM_INTERVAL: Duration = Duration::from_millis(1_200);

#[derive(Default)]
struct Interim {
    covered: usize,
    last: Option<Instant>,
}

impl Interim {
    /// Reports whether the audio accumulated since the last pass justifies one.
    fn due(&mut self, buffered: usize, rate: u32, now: Instant) -> bool {
        let needed = usize::try_from(u64::from(rate) * u64::from(INTERIM_AUDIO_MILLIS) / 1_000)
            .unwrap_or(usize::MAX);
        let fresh_frames = buffered.saturating_sub(self.covered) / 2;
        if rate == 0 || fresh_frames < needed.max(1) {
            return false;
        }
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < INTERIM_INTERVAL)
        {
            return false;
        }
        self.covered = buffered;
        self.last = Some(now);
        true
    }
}

/// The most audio one input stream may buffer, in bytes.
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;

/// The source one input stream is bound to for as long as it lasts.
#[derive(Clone, PartialEq, Eq)]
struct Binding {
    device: String,
    generation: u64,
    rate: u32,
    diagnostic: bool,
}

/// One input stream's transcription state.
///
/// Audio is buffered as it arrives and every transcription runs in a task of its
/// own, so a chunk - above all the commit - is never held up behind a pass that
/// is still running. The model behind those passes is resolved once for the
/// whole stream.
struct SttSession {
    host: Host,
    trace: Arc<parking_lot::Mutex<crate::voice::latency::TurnTrace>>,
    buffer: Vec<u8>,
    binding: Option<Binding>,
    resolved: Option<crate::voice::ResolvedStt>,
    interim: Interim,
    interim_task: Option<(CancellationToken, tokio::task::JoinHandle<Result<String>>)>,
    /// A pass over the audio as it stood when the client asked for one, with
    /// the bytes it covered.
    speculative_task: Option<(
        usize,
        CancellationToken,
        tokio::task::JoinHandle<Result<String>>,
    )>,
    /// A finished speculation the commit reuses as it is.
    speculative_ready: Option<(usize, String, bool, Option<crate::chat::SpeculativeTurn>)>,
    /// The client asked for one batch transcription at the commit, so the
    /// recognizer is saved for it: no interim pass and no speculation run
    /// while the speaker is still talking.
    batch_only: bool,
    finished: bool,
}

impl SttSession {
    fn new(host: Host) -> Self {
        Self {
            host,
            trace: Arc::new(parking_lot::Mutex::new(
                crate::voice::latency::TurnTrace::new(),
            )),
            buffer: Vec::new(),
            binding: None,
            resolved: None,
            interim: Interim::default(),
            interim_task: None,
            speculative_task: None,
            speculative_ready: None,
            batch_only: false,
            finished: false,
        }
    }

    /// Applies one event and answers the transcripts the client should see.
    async fn handle(&mut self, event: StreamEvent) -> Result<Vec<w::Transcription>, ConnectError> {
        match event {
            StreamEvent::Closed => {
                self.cancel_tasks();
                self.finished = true;
                Ok(Vec::new())
            }
            StreamEvent::Chunk(Err(error)) => Err(error),
            StreamEvent::Chunk(Ok(chunk)) => self.on_chunk(chunk).await,
            StreamEvent::Interim(result) => Ok(self.interim_done(result)),
            StreamEvent::Speculative(result) => self.speculative_done(result).await,
        }
    }

    /// Applies one client chunk: audio, an interruption, or the commit.
    ///
    /// A batch-only stream saves the recognizer for the commit alone, so its
    /// chunks still resolve the engine - which keeps pre-warming the local
    /// dialogue and speech models while the speaker talks - but never start
    /// an interim pass or a speculation.
    async fn on_chunk(
        &mut self,
        chunk: w::AudioInput,
    ) -> Result<Vec<w::Transcription>, ConnectError> {
        let mut answers = Vec::new();
        if chunk.interrupt {
            self.interrupt(&chunk).await?;
        }
        if chunk.batch_only && !self.batch_only {
            self.batch_only = true;
            self.trace.lock().set_batch_only(true);
        }
        if chunk.turn_detect_ms > 0 {
            self.trace.lock().set_turn_detect_ms(chunk.turn_detect_ms);
        }
        if !chunk.pcm.is_empty() {
            self.accept(&chunk)?;
            self.stt().await?;
        }
        if !self.batch_only {
            if chunk.speculative && !chunk.commit {
                answers.extend(self.speculate().await?);
            } else if !chunk.commit {
                self.interim_pass().await?;
            }
        }
        if chunk.commit {
            answers.extend(self.commit(&chunk).await?);
        }
        Ok(answers)
    }

    /// Stops the companion's playback, because the speaker took the turn back.
    async fn interrupt(&mut self, chunk: &w::AudioInput) -> Result<(), ConnectError> {
        let device = chunk.device_id.clone();
        let generation = chunk.generation;
        self.host
            .call(move |actor| {
                Box::pin(async move {
                    let companion = crate::device::active(actor, &device, generation)?
                        .companion_id
                        .clone();
                    crate::voice::stop_speech(actor, &companion);
                    Ok(())
                })
            })
            .await
            .map_err(rpc)
    }

    /// Binds the stream's source, buffers the audio and drops a speculation the
    /// new audio has overtaken.
    fn accept(&mut self, chunk: &w::AudioInput) -> Result<(), ConnectError> {
        let binding = Binding {
            device: chunk.device_id.clone(),
            generation: chunk.generation,
            rate: chunk.sample_rate,
            diagnostic: chunk.diagnostic,
        };
        match &self.binding {
            Some(previous) if previous != &binding => {
                return Err(ConnectError::aborted("audio source changed"));
            }
            Some(_) => {}
            None => {
                self.trace.lock().stream_started();
                self.binding = Some(binding);
            }
        }
        if self.buffer.len() + chunk.pcm.len() > MAX_INPUT_BYTES {
            return Err(ConnectError::resource_exhausted("audio input too large"));
        }
        self.buffer.extend_from_slice(&chunk.pcm);
        self.drop_overtaken();
        Ok(())
    }

    /// Drops a speculation the speaker has already talked past: the turn it
    /// drafted is no longer the turn the client will commit.
    fn drop_overtaken(&mut self) {
        let covered = self
            .speculative_ready
            .as_ref()
            .map(|(covered, ..)| *covered)
            .or_else(|| self.speculative_task.as_ref().map(|(covered, ..)| *covered));
        if covered.is_some_and(|covered| covered < self.buffer.len()) {
            self.cancel_interim();
            self.cancel_speculation();
        }
    }

    fn cancel_interim(&mut self) {
        if let Some((cancel, _)) = self.interim_task.take() {
            cancel.cancel();
        }
    }

    /// Stops the speculative pass and drops the answer it already made, whose
    /// draft stops with it.
    fn cancel_speculation(&mut self) {
        if let Some((_, cancel, _)) = self.speculative_task.take() {
            cancel.cancel();
        }
        drop(self.speculative_ready.take());
    }

    fn cancel_tasks(&mut self) {
        self.cancel_interim();
        self.cancel_speculation();
    }

    /// The engine and rate this stream transcribes at, resolved once.
    async fn stt(&mut self) -> Result<(crate::model::Model, u32), ConnectError> {
        let Some(binding) = self.binding.clone() else {
            return Err(ConnectError::internal("audio source is missing"));
        };
        if self.resolved.is_none() {
            let resolved = crate::voice::resolve_stt(
                &self.host,
                binding.device,
                binding.generation,
                binding.diagnostic,
            )
            .await
            .map_err(rpc)?;
            self.resolved = Some(resolved);
        }
        let Some(resolved) = self.resolved.as_ref() else {
            return Err(ConnectError::internal("transcription is unavailable"));
        };
        Ok((resolved.model.clone(), binding.rate))
    }

    /// Starts an interim pass once the speaker has added enough audio for one.
    async fn interim_pass(&mut self) -> Result<(), ConnectError> {
        if self.interim_task.is_some() {
            return Ok(());
        }
        let Some(binding) = self.binding.clone() else {
            return Ok(());
        };
        if !self
            .interim
            .due(self.buffer.len(), binding.rate, Instant::now())
        {
            return Ok(());
        }
        let (model, rate) = self.stt().await?;
        let pcm = self.buffer.clone();
        let token = self.host.shutdown.child_token();
        let cancel = token.clone();
        let task =
            tokio::spawn(async move { crate::voice::transcribe(&model, rate, pcm, &cancel).await });
        self.interim_task = Some((token, task));
        Ok(())
    }

    /// A finished interim pass answers with what it heard, without taking the
    /// turn.
    fn interim_done(&mut self, result: Result<String>) -> Vec<w::Transcription> {
        self.interim_task = None;
        match result {
            Ok(text) if !text.trim().is_empty() => vec![w::Transcription {
                text,
                is_final: false,
                ..Default::default()
            }],
            Ok(_) => Vec::new(),
            Err(error) => {
                tracing::debug!(%error, "the interim transcript was skipped");
                Vec::new()
            }
        }
    }

    /// Speculates the turn the client is about to commit.
    async fn speculate(&mut self) -> Result<Vec<w::Transcription>, ConnectError> {
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }
        // A local engine answers one request at a time, so the interim pass
        // gives way to the speculation the client is waiting for.
        self.cancel_interim();
        self.cancel_speculation();
        self.trace.lock().speculative_started();
        let covered = self.buffer.len();
        let (model, rate) = self.stt().await?;
        let pcm = self.buffer.clone();
        let token = self.host.shutdown.child_token();
        let cancel = token.clone();
        let task =
            tokio::spawn(async move { crate::voice::transcribe(&model, rate, pcm, &cancel).await });
        self.speculative_task = Some((covered, token, task));
        Ok(Vec::new())
    }

    /// A finished speculation tells the client whether the turn is over, so it
    /// can commit without waiting for the speaker to stop.
    async fn speculative_done(
        &mut self,
        result: Result<String>,
    ) -> Result<Vec<w::Transcription>, ConnectError> {
        let Some((covered, _, _)) = self.speculative_task.take() else {
            return Ok(Vec::new());
        };
        let text = match result {
            Ok(text) => text,
            Err(error) => {
                tracing::debug!(%error, "the speculative transcript was skipped");
                return Ok(Vec::new());
            }
        };
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let completeness = ene_core::turn_detect::assess_turn_completeness(&text);
        let turn_complete = completeness == ene_core::turn_detect::TurnCompleteness::Complete;
        let draft = self.draft(completeness, &text).await?;
        let answer = w::Transcription {
            text: text.clone(),
            is_final: false,
            turn_complete_hint: turn_complete,
            ..Default::default()
        };
        self.speculative_ready = Some((covered, text, turn_complete, draft));
        Ok(vec![answer])
    }

    /// Starts the draft the committed turn reuses, when nothing about this
    /// stream forbids speculating.
    async fn draft(
        &mut self,
        completeness: ene_core::turn_detect::TurnCompleteness,
        text: &str,
    ) -> Result<Option<crate::chat::SpeculativeTurn>, ConnectError> {
        let Some(binding) = self.binding.clone() else {
            return Ok(None);
        };
        let single = self
            .resolved
            .as_ref()
            .is_some_and(|resolved| resolved.companions.len() == 1);
        if binding.diagnostic
            || !single
            || completeness == ene_core::turn_detect::TurnCompleteness::Incomplete
        {
            return Ok(None);
        }
        let Some(companion) = self
            .resolved
            .as_ref()
            .and_then(|resolved| resolved.companions.first().cloned())
        else {
            return Ok(None);
        };
        match crate::chat::start_speculative_turn(&self.host, companion, text.to_owned()).await {
            Ok(turn) => Ok(Some(turn)),
            Err(error) => {
                tracing::debug!(%error, "the speculative turn was not started");
                Ok(None)
            }
        }
    }

    /// The client is done speaking: answers with the final transcript.
    async fn commit(
        &mut self,
        chunk: &w::AudioInput,
    ) -> Result<Vec<w::Transcription>, ConnectError> {
        self.trace.lock().commit_received();
        self.cancel_interim();
        let Some(binding) = self.binding.clone() else {
            return Ok(Vec::new());
        };
        if binding.device != chunk.device_id
            || binding.generation != chunk.generation
            || binding.diagnostic != chunk.diagnostic
        {
            return Err(ConnectError::aborted(
                "audio commit does not match its source",
            ));
        }
        self.interim = Interim::default();
        let (text, speculative_hit, draft, turn_complete) = self.transcript().await?;
        // The binding stays until the transcript is made: the fresh path of
        // `transcript` still resolves the engine through it.
        self.binding = None;
        self.trace.lock().stt_done(speculative_hit, turn_complete);
        let transcription = crate::voice::submit_voice_transcript(
            &self.host,
            crate::voice::TranscriptionTarget {
                device: binding.device,
                generation: binding.generation,
                diagnostic: binding.diagnostic,
            },
            text,
            Some(self.trace.clone()),
            draft,
        )
        .await
        .map_err(rpc)?;
        Ok(vec![transcription])
    }

    /// The final transcript of the audio buffered so far, reusing a speculation
    /// that already covers all of it.
    ///
    /// A speculation that covers less audio than the speaker has since added is
    /// stale, and its draft stops with it.
    async fn transcript(
        &mut self,
    ) -> Result<(String, bool, Option<crate::chat::SpeculativeTurn>, bool), ConnectError> {
        let covered = self.buffer.len();
        if let Some((at, text, turn_complete, draft)) = self.speculative_ready.take() {
            if at == covered {
                return Ok((text, true, draft, turn_complete));
            }
            drop(draft);
        }
        if let Some((at, cancel, task)) = self.speculative_task.take() {
            if at == covered {
                let text = task
                    .await
                    .map_err(|_| ConnectError::internal("the speculative pass stopped"))?
                    .map_err(rpc)?;
                let turn_complete = turn_complete(&text);
                return Ok((text, true, None, turn_complete));
            }
            cancel.cancel();
        }
        let (model, rate) = self.stt().await?;
        let pcm = std::mem::take(&mut self.buffer);
        let cancel = self.host.shutdown.child_token();
        let _guard = cancel.clone().drop_guard();
        let text = crate::voice::transcribe(&model, rate, pcm, &cancel)
            .await
            .map_err(rpc)?;
        let turn_complete = turn_complete(&text);
        Ok((text, false, None, turn_complete))
    }
}

/// Whether a transcript reads as a finished turn.
fn turn_complete(text: &str) -> bool {
    ene_core::turn_detect::assess_turn_completeness(text)
        == ene_core::turn_detect::TurnCompleteness::Complete
}

/// One thing the input stream produced: a client chunk or a finished pass.
enum StreamEvent {
    /// The client closed the stream, or the host is stopping.
    Closed,
    Chunk(Result<w::AudioInput, ConnectError>),
    Interim(Result<String>),
    Speculative(Result<String>),
}

/// Waits for the next thing the stream produces.
///
/// A finished pass is one branch of the same select as the client's next chunk,
/// so a pass that is still running never delays a chunk, and above all never
/// delays a commit.
async fn next_event(
    host: &Host,
    requests: &mut InboundStream<w::AudioInput>,
    session: &mut SttSession,
) -> StreamEvent {
    let interim = session.interim_task.is_some();
    let speculative = session.speculative_task.is_some();
    tokio::select! {
        () = host.shutdown.cancelled() => StreamEvent::Closed,
        item = requests.next() => match item {
            None => StreamEvent::Closed,
            Some(Ok(request)) => StreamEvent::Chunk(Ok(request.to_owned_message())),
            Some(Err(error)) => StreamEvent::Chunk(Err(error)),
        },
        result = await_interim(&mut session.interim_task), if interim => StreamEvent::Interim(result),
        result = await_speculative(&mut session.speculative_task), if speculative => StreamEvent::Speculative(result),
    }
}

async fn await_interim(
    task: &mut Option<(CancellationToken, tokio::task::JoinHandle<Result<String>>)>,
) -> Result<String> {
    match task {
        Some((_, handle)) => handle.await.context("the interim pass stopped")?,
        None => std::future::pending().await,
    }
}

async fn await_speculative(
    task: &mut Option<(
        usize,
        CancellationToken,
        tokio::task::JoinHandle<Result<String>>,
    )>,
) -> Result<String> {
    match task {
        Some((_, _, handle)) => handle.await.context("the speculative pass stopped")?,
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

    #[test]
    fn an_interim_pass_waits_for_fresh_audio_and_a_spacing_gap() {
        let mut interim = Interim::default();
        let start = Instant::now();
        // 0.4 s of 24 kHz audio is not enough for a pass.
        assert!(!interim.due(19_200, 24_000, start));
        // 0.8 s is, and the first pass is emitted straight away.
        assert!(interim.due(38_400, 24_000, start));
        // The same buffer twice is not new audio.
        assert!(!interim.due(38_400, 24_000, start + Duration::from_secs(2)));
        // Fresh audio inside the spacing window is still held back.
        assert!(!interim.due(76_800, 24_000, start + Duration::from_millis(500)));
        assert!(interim.due(76_800, 24_000, start + Duration::from_millis(1_300)));
        assert!(!interim.due(76_800, 0, start + Duration::from_secs(30)));
    }

    async fn test_server() -> Result<(String, impl Future<Output = Result<()>>)> {
        let state = tempfile::tempdir()?;
        // `server::run` creates the avatar directory before the actor starts.
        std::fs::create_dir(state.path().join("avatars"))?;
        let (host, actor) = Actor::start(state.path().to_owned()).await?;
        let (endpoint, server) = crate::server::test_endpoint(host.clone()).await?;
        Ok((endpoint, async move {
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
        let client = w::HostServiceClient::new(http, config);
        let character = client
            .import_character(w::ImportRequest {
                package: Some(w::CharacterPackage {
                    version: 1,
                    avatar: large_vrm(8 * 1024 * 1024),
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            })
            .await?
            .into_owned();
        assert!(character.avatar.ends_with(".vrm"));
        shutdown.await?;
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_h2c_clients_receive_an_initial_snapshot() -> Result<()> {
        let (endpoint, shutdown) = test_server().await?;
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let client = w::HostServiceClient::new(http, config);
        let mut stream = client.subscribe(w::SubscribeRequest::default()).await?;
        let Some(first) = stream.message::<w::Event>().await? else {
            anyhow::bail!("missing first snapshot");
        };
        let Some(Payload::Snapshot(snapshot)) = first.to_owned_message().payload else {
            anyhow::bail!("wrong initial event kind");
        };
        assert_eq!(snapshot.companions[0].id, "ene");
        let (http, config) = w::connect(&endpoint, "wrong-token")?;
        let error = w::HostServiceClient::new(http, config)
            .get_snapshot(w::Empty::default())
            .await
            .expect_err("a wrong token must be rejected");
        assert_eq!(error.code, connectrpc::ErrorCode::Unauthenticated);
        drop(stream);
        shutdown.await?;
        Ok(())
    }

    #[tokio::test]
    async fn switching_active_device_delivers_audio_stop_to_previous_subscriber() -> Result<()> {
        let (endpoint, shutdown) = test_server().await?;
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let clients = w::ClientServiceClient::new(http.clone(), config.clone());
        let voice = w::VoiceServiceClient::new(http, config);
        for dev in ["dev-a", "dev-b"] {
            clients
                .register_device(w::DeviceChange {
                    device: Some(w::Device {
                        id: dev.into(),
                        label: dev.into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                })
                .await?;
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
        shutdown.await?;
        Ok(())
    }
}
