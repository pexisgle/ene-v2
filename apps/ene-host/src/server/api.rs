use crate::character::CharacterPackages as _;
use crate::configuration::ConfigurationCommands as _;
use crate::device::{DeviceCommands as _, perception::PerceptionCommands as _};
use crate::memory::MemoryCommands as _;
use crate::voice::VoiceCapture as _;
use crate::voice::VoiceCommands as _;
use crate::work::WorkCommands as _;

use super::auth;
use crate::{actor::Host, error::rpc, mcp::Mcp, store};
use anyhow::Result;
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

pub(super) fn router(host: Host, guard: auth::Guard) -> axum::Router {
    let api = Arc::new(Api(host));
    let router = w::HostServiceExt::register(api.clone(), connectrpc::Router::new());
    let router = w::ChatServiceExt::register(api.clone(), router);
    let router = w::SettingsServiceExt::register(api.clone(), router);
    let router = w::WorkServiceExt::register(api.clone(), router);
    let router = w::VoiceServiceExt::register(api.clone(), router);
    let router = w::ClientServiceExt::register(api, router);
    let router = router.with_route_limits(
        "/ene.host.v2.HostService/ImportCharacter",
        connectrpc::Limits::default().with_max_message_size(48 * 1024 * 1024),
    );
    axum::Router::new()
        .nest_service("/rpc", router.into_axum_router())
        .layer(middleware::from_fn_with_state(guard, auth::authenticate))
}

struct Api(Host);

impl Api {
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

mod settings;

#[allow(refining_impl_trait)]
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
                Box::pin(async move { actor.prepare_character_export(request).await })
            })
            .await
            .map_err(rpc)?;
        tokio::select! {
            () = self.0.shutdown.cancelled() => Err(ConnectError::unavailable("host is stopped")),
            package = export.finish() => Response::ok(package),
        }
    }
    unary!(
        import_character,
        w::ImportRequest,
        w::Character,
        |actor, req| actor.import_character(req).await
    );
    unary!(get_mind, w::Id, w::Mind, |actor, req| actor
        .mind(&req.id)
        .await);
    unary!(put_mind, w::MindChange, w::Mind, |actor, req| actor
        .put_mind(req)
        .await);
    async fn search_memories(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::MemoryQuery>,
    ) -> ServiceResult<w::Memories> {
        let cancel = self.0.shutdown.child_token();
        let _cancel = cancel.clone().drop_guard();
        let memories = self
            .0
            .search_memories(request.to_owned_message(), &cancel)
            .await
            .map_err(rpc)?;
        Response::ok(memories)
    }
    unary!(
        change_memory,
        w::MemoryChange,
        w::MemoryChangeResult,
        |actor, req| actor.change_memory(req).await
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
        let model = models.model(selection, connection).await.map_err(rpc)?;
        let system = format!(
            "Reply once using the following fictional character profile.\n{}",
            crate::character::profile_prompt(&profile)
        );
        let text = model.text(&system, &request.input).await.map_err(rpc)?;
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

#[allow(refining_impl_trait)]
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

#[allow(refining_impl_trait)]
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
        .stop_work(req)
        .await);
    unary!(close, w::StopRequest, w::Empty, |actor, req| actor
        .close_work(req)
        .await);
}

#[allow(refining_impl_trait)]
impl w::ClientService for Api {
    unary!(
        set_capabilities,
        w::DeviceCapabilityChange,
        w::Device,
        |actor, req| crate::device::grants::set(actor, req).await
    );
    unary!(register_device, w::DeviceChange, w::Device, |actor, req| {
        actor.register_device(req).await
    });
    unary!(
        activate,
        w::ActivationRequest,
        w::Activation,
        |actor, req| actor.activate(req).await
    );
    unary!(
        get_perception_frame,
        w::PerceptionFrameRequest,
        w::ScreenFrame,
        |actor, req| actor.perception_frame(&req)
    );
    unary!(report_perception, w::Perception, w::Empty, |actor, req| {
        actor.perception(req).await
    });
    unary!(claim, w::DeviceClaim, w::DeviceOperation, |actor, req| {
        actor.claim_device(req)
    });
    unary!(complete, w::DeviceResult, w::Empty, |actor, req| actor
        .complete_device(req));

    async fn operations(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::AudioSubscription>,
    ) -> ServiceResult<ServiceStream<w::DeviceOperation>> {
        let request = request.to_owned_message();
        let generation = request.generation;
        let device_id = request.device_id.clone();
        let host = self.0.clone();
        let (pending, mut rx) = host
            .call(move |actor| {
                Box::pin(async move {
                    actor.require_device(&request.device_id, generation)?;
                    let pending = actor
                        .device_ops
                        .values()
                        .filter(|op| {
                            op.operation.device_id == request.device_id
                                && (generation == 0 || op.operation.generation == generation)
                        })
                        .map(|op| op.operation.clone())
                        .collect::<Vec<_>>();
                    Ok((pending, actor.operations.subscribe()))
                })
            })
            .await
            .map_err(rpc)?;
        let stream: ServiceStream<w::DeviceOperation> = Box::pin(async_stream::try_stream! {
            for value in pending { yield value; }
            while let Some(value) = receive(&host, &mut rx).await? {
                if value.device_id == device_id && (generation == 0 || value.generation == generation) {
                    yield value;
                }
            }
        });
        Response::ok(stream)
    }
}

#[allow(refining_impl_trait)]
impl w::VoiceService for Api {
    unary!(speak, w::SpeakRequest, w::Empty, |actor, req| actor
        .speak(req)
        .await);

    async fn input(
        &self,
        _: RequestContext,
        mut requests: InboundStream<w::AudioInput>,
    ) -> ServiceResult<ServiceStream<w::Transcription>> {
        let host = self.0.clone();
        let stream: ServiceStream<w::Transcription> = Box::pin(async_stream::try_stream! {
            let mut buffer = Vec::new();
            let mut binding = None::<(String, u64, u32, bool)>;
            let mut interim = Interim::default();
            loop {
                let item = tokio::select! {
                    () = host.shutdown.cancelled() => break,
                    item = requests.next() => item,
                };
                let Some(item) = item else { break; };
                let chunk = item?.to_owned_message();
                if chunk.interrupt {
                    let device = chunk.device_id.clone();
                    let generation = chunk.generation;
                    host.call(move |actor| Box::pin(async move {
                        let companion = actor.active(&device, generation)?.companion_id.clone();
                        actor.stop_speech(&companion);
                        Ok(())
                    })).await.map_err(rpc)?;
                }
                if !chunk.pcm.is_empty() {
                    let current = (chunk.device_id.clone(), chunk.generation, chunk.sample_rate, chunk.diagnostic);
                    if binding.as_ref().is_some_and(|previous| previous != &current) {
                        Err(ConnectError::aborted("audio source changed"))?;
                    }
                    binding = Some(current);
                    if buffer.len() + chunk.pcm.len() > 4 * 1024 * 1024 {
                        Err(ConnectError::resource_exhausted("audio input too large"))?;
                    }
                    buffer.extend(&chunk.pcm);
                }
                // While the speaker keeps talking, an interim pass keeps the
                // live transcript moving; it never takes the turn.
                if !chunk.commit
                    && let Some((device, generation, rate, diagnostic)) = binding.clone()
                    && interim.due(buffer.len(), rate, Instant::now())
                {
                    let capture = crate::voice::AudioCapture {
                        device, generation, rate, pcm: buffer.clone(),
                        request_key: chunk.request_key.clone(), diagnostic, finalize: false,
                    };
                    match host.transcribe(capture).await {
                        Ok(transcription) => yield transcription,
                        Err(error) => tracing::debug!(%error, "the interim transcript was skipped"),
                    }
                }
                if chunk.commit && let Some((device, generation, rate, diagnostic)) = binding.take() {
                    if device != chunk.device_id || generation != chunk.generation || chunk.request_key.is_empty() || diagnostic != chunk.diagnostic {
                        Err(ConnectError::aborted("audio commit does not match its source"))?;
                    }
                    interim = Interim::default();
                    yield host.transcribe(crate::voice::AudioCapture {
                        device, generation, rate, pcm: std::mem::take(&mut buffer),
                        request_key: chunk.request_key, diagnostic, finalize: true,
                    }).await.map_err(rpc)?;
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
                    actor.require_device(&request.device_id, generation)?;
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
                let device = device_id.clone();
                let binding = value.generation;
                let active = host.call(move |actor| Box::pin(async move {
                    Ok(actor.active(&device, binding).is_ok())
                })).await.map_err(rpc)?;
                if active { yield value; }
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
    use tokio_util::sync::CancellationToken;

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

    #[tokio::test]
    async fn authenticated_h2c_clients_receive_an_initial_snapshot() -> Result<()> {
        let state = tempfile::tempdir()?;
        std::fs::create_dir(state.path().join("conversations"))?;
        let (host, actor) = Actor::start(state.path().to_owned()).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/rpc", listener.local_addr()?);
        let shutdown = CancellationToken::new();
        let server = tokio::spawn({
            let shutdown = shutdown.clone();
            let host = host.clone();
            async move {
                axum::serve(
                    listener,
                    router(
                        host,
                        auth::Guard::with_allowed_hosts("test-token".into(), ""),
                    ),
                )
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
            }
        });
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
        host.shutdown.cancel();
        shutdown.cancel();
        server.await??;
        actor.await?;
        Ok(())
    }

    #[tokio::test]
    async fn switching_active_device_delivers_audio_stop_to_previous_subscriber() -> Result<()> {
        let state = tempfile::tempdir()?;
        std::fs::create_dir(state.path().join("conversations"))?;
        let (host, actor) = Actor::start(state.path().to_owned()).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/rpc", listener.local_addr()?);
        let shutdown = CancellationToken::new();
        let server = tokio::spawn({
            let shutdown = shutdown.clone();
            let host = host.clone();
            async move {
                axum::serve(
                    listener,
                    router(
                        host,
                        auth::Guard::with_allowed_hosts("test-token".into(), ""),
                    ),
                )
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
            }
        });
        let (http, config) = w::connect(&endpoint, "test-token")?;
        let clients = w::ClientServiceClient::new(http.clone(), config.clone());
        let voice = w::VoiceServiceClient::new(http, config);
        for dev in ["dev-a", "dev-b"] {
            clients
                .register_device(w::DeviceChange {
                    mutation: Some(w::Mutation {
                        request_key: format!("reg-{dev}"),
                        ..Default::default()
                    })
                    .into(),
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
                mutation: Some(w::Mutation {
                    request_key: "act-a".into(),
                    ..Default::default()
                })
                .into(),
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
                mutation: Some(w::Mutation {
                    request_key: "act-b".into(),
                    ..Default::default()
                })
                .into(),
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
        host.shutdown.cancel();
        shutdown.cancel();
        server.await??;
        actor.await?;
        Ok(())
    }
}
