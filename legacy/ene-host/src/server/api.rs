//! The RPC as its services declare it. A method hands its request to the actor or
//! to a job and turns a failure into a status; it decides nothing itself.

// The service methods are `async fn`s, which name a more specific future than
// the trait's `impl Future`.
#![expect(
    refining_impl_trait,
    reason = "async fn handlers refine the trait's future"
)]

use super::auth;
use crate::{
    actor::Host,
    device::link::{self, Heartbeat},
    error::{invalid, rpc},
    store,
};
use anyhow::{Context, Result};
use axum::middleware;
use connectrpc::{
    ConnectError, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult,
    ServiceStream,
};
use ene_rpc as w;
use futures_util::{StreamExt as _, TryStreamExt as _};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;

pub(crate) fn router(host: Host, guard: auth::Guard) -> axum::Router {
    let api = Arc::new(Api(host));
    let router = w::HostServiceExt::register(api.clone(), connectrpc::Router::new());
    let router = w::ChatServiceExt::register(api.clone(), router);
    let router = w::SettingsServiceExt::register(api.clone(), router);
    let router = w::DebugServiceExt::register(api.clone(), router);
    let router = w::VoiceServiceExt::register(api.clone(), router);
    let router = w::ClientServiceExt::register(api.clone(), router);
    let router = w::ProviderServiceExt::register(api, router);
    // Both carry a whole 3D model.
    let large = connectrpc::Limits::default()
        .with_max_request_body_size(w::CharacterPackage::MAX_BYTES)
        .with_max_message_size(w::CharacterPackage::MAX_BYTES);
    let router = router
        .with_route_limits("/ene.host.v2.HostService/ImportCharacter", large)
        .with_route_limits("/ene.host.v2.HostService/PutAvatar", large);
    axum::Router::new()
        .nest_service("/rpc", router.into_axum_router())
        .layer(middleware::from_fn_with_state(guard, auth::authenticate))
}

struct Api(Host);

impl Api {
    /// Runs `job` beside the actor and to its end, even when the client that asked
    /// for it is gone.
    async fn run_job<T: Send + 'static>(
        &self,
        job: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let (reply, receive) = tokio::sync::oneshot::channel();
        self.0
            .call(async move |actor| {
                actor.jobs.spawn(async move {
                    let _closed = reply.send(job.await);
                });
                Ok(())
            })
            .await?;
        receive.await.context("host stopped during the job")?
    }

    async fn connection(&self, id: String) -> Result<w::Connection, ConnectError> {
        self.0
            .call(async move |actor| actor.connection(&id).await)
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
            let value = self.0.call(async move |$actor| $body).await.map_err(rpc)?;
            Response::ok(value)
        }
    };
}

mod provider;
mod settings;

impl w::HostService for Api {
    unary!(put_companion, w::Companion, w::Companion, |actor, req| {
        actor.put_companion(req).await
    });
    unary!(delete_companion, w::Id, w::Empty, |actor, req| actor
        .delete_companion(req)
        .await);
    async fn export_character(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ExportRequest>,
    ) -> ServiceResult<w::CharacterExport> {
        let job = crate::companion::package::export(&self.0, request.to_owned_message());
        Response::ok(guarded(&self.0, job).await?)
    }
    async fn get_avatar(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Id>,
    ) -> ServiceResult<w::Avatar> {
        let id = request.to_owned_message().id;
        let data = guarded(&self.0, self.0.avatars.read(&id)).await?;
        Response::ok(w::Avatar {
            data,
            ..Default::default()
        })
    }
    async fn put_avatar(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::Avatar>,
    ) -> ServiceResult<w::Id> {
        let model = request.to_owned_message().data;
        let id = guarded(&self.0, self.0.avatars.store(model)).await?;
        Response::ok(w::Id {
            id,
            ..Default::default()
        })
    }
    async fn import_character(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::ImportRequest>,
    ) -> ServiceResult<w::Companion> {
        let job = crate::companion::package::import(&self.0, request.to_owned_message());
        Response::ok(guarded(&self.0, job).await?)
    }
    async fn subscribe(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, w::Empty>,
    ) -> ServiceResult<ServiceStream<w::Event>> {
        let host = self.0.clone();
        let stream: ServiceStream<w::Event> = Box::pin(async_stream::try_stream! {
            // A subscriber that falls behind starts over from the whole state.
            'subscribe: loop {
                let (state, mut events) = host
                    .call(async |actor| actor.subscribe().await)
                    .await
                    .map_err(rpc)?;
                for event in state {
                    yield event;
                }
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
            items: crate::work::runs::all(&mut db).await?,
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
        let memories = guarded(
            &self.0,
            crate::memory::search(&self.0, request.to_owned_message()),
        )
        .await?;
        Response::ok(memories)
    }
    unary!(change_memory, w::MemoryChange, w::Memory, |actor, req| {
        crate::memory::change(actor, req).await
    });
    unary!(erase_memory, w::MemoryErasure, w::Empty, |actor, req| {
        crate::memory::erase(actor, req).await?;
        Ok(w::Empty::default())
    });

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
        requests: InboundStream<w::DeviceMessage>,
    ) -> ServiceResult<ServiceStream<w::HostMessage>> {
        let messages = requests.map(|message| Ok(message?.to_owned_message()));
        let answers = link::serve(self.0.clone(), messages, Heartbeat::default());
        let stream: ServiceStream<w::HostMessage> = Box::pin(answers.map(Ok));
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
        requests: InboundStream<w::AudioInput>,
    ) -> ServiceResult<ServiceStream<w::Transcription>> {
        let stopping = self.0.shutdown.clone().cancelled_owned();
        let events = requests.take_until(stopping).map(|request| {
            let event = request
                .ok()
                .and_then(|audio| audio.to_owned_message().event);
            event.ok_or_else(|| invalid("audio event required"))
        });
        let heard = crate::voice::listen(self.0.clone(), events.boxed());
        let stream: ServiceStream<w::Transcription> = Box::pin(heard.map_err(rpc));
        Response::ok(stream)
    }

    async fn output(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, w::AudioSubscription>,
    ) -> ServiceResult<ServiceStream<w::AudioOutput>> {
        let device = request.to_owned_message().device_id;
        let host = self.0.clone();
        let mut packets = host.audio.subscribe();
        let stream: ServiceStream<w::AudioOutput> = Box::pin(async_stream::try_stream! {
            while let Some(packet) = receive(&host, &mut packets).await? {
                if packet.device_id == device {
                    yield packet.output;
                }
            }
        });
        Response::ok(stream)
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
    use crate::{
        actor::Actor,
        companion::avatars,
        testing::{TestHost, holds},
    };
    use ene_rpc::event::Payload;
    use http::{HeaderValue, header::AUTHORIZATION};

    #[tokio::test]
    async fn an_avatar_above_the_default_body_size_travels_both_ways() -> Result<()> {
        let host = TestHost::new().await?;
        let (_serving, http, config) = host.served().await?;
        let config = config.with_default_max_message_size(w::CharacterPackage::MAX_BYTES);
        let client = w::HostServiceClient::new(http, config);
        let model = avatars::vrm(&serde_json::json!({"name": "x".repeat(8 * 1024 * 1024)}));
        let stored = client
            .put_avatar(w::Avatar {
                data: model.clone(),
                ..Default::default()
            })
            .await?
            .into_owned();
        let avatar = client.get_avatar(stored).await?.into_owned();
        assert_eq!(avatar.data, model);
        let unused = client
            .get_avatar(w::Id {
                id: "0".repeat(64),
                ..Default::default()
            })
            .await
            .expect_err("no model has this ID");
        assert_eq!(unused.code, connectrpc::ErrorCode::NotFound);
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_call_carries_a_reason_the_client_can_read() -> Result<()> {
        let host = TestHost::new().await?;
        let (_serving, http, config) = host.served().await?;
        let client = w::HostServiceClient::new(http.clone(), config.clone());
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
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_h2c_clients_receive_an_initial_snapshot() -> Result<()> {
        let host = TestHost::new().await?;
        let (_serving, http, config) = host.served().await?;
        let client = w::HostServiceClient::new(http.clone(), config.clone());
        let mut stream = client.subscribe(w::Empty::default()).await?;
        let Some(first) = stream.message::<w::Event>().await? else {
            anyhow::bail!("missing first snapshot");
        };
        let Some(Payload::Snapshot(snapshot)) = first.to_owned_message().payload else {
            anyhow::bail!("wrong initial event kind");
        };
        assert_eq!(snapshot.companions[0].id, "ene");
        let wrong = HeaderValue::from_static("Bearer wrong-token");
        let config = config.with_default_headers([(AUTHORIZATION, wrong)].into_iter().collect());
        let error = w::HostServiceClient::new(http, config)
            .delete_companion(w::Id::default())
            .await
            .expect_err("a wrong token must be rejected");
        assert_eq!(error.code, connectrpc::ErrorCode::Unauthenticated);
        drop(stream);
        Ok(())
    }

    type Clients = w::ClientServiceClient<connectrpc::client::HttpClient>;

    fn device_message(payload: w::device_message::Payload) -> w::DeviceMessage {
        w::DeviceMessage {
            payload: Some(payload),
            ..Default::default()
        }
    }

    /// Opens a device stream the way a client does. The task ends with the stream,
    /// and answers whether the host ended it.
    async fn device(clients: &Clients, id: &str) -> Result<tokio::task::JoinHandle<bool>> {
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
            // The device keeps its end open while it listens.
            let _open = send;
            while let Ok(Some(_)) = receive.message::<w::HostMessage>().await {}
            true
        }))
    }

    /// Waits until the host holds `id` with a live link, or without one.
    async fn linked(host: &TestHost, id: &str, connected: bool) -> Result<()> {
        let id = ene_core::id::ClientId::try_from(id.to_owned())?;
        holds(async || {
            let id = id.clone();
            let linked = async move |actor: &mut Actor| {
                let device = actor.devices.get(&id);
                Ok(device.is_some_and(crate::device::Device::connected))
            };
            Ok(host.call(linked).await? == connected)
        })
        .await
    }

    #[tokio::test]
    async fn a_dropped_device_is_noticed_and_a_device_notices_a_stopped_host() -> Result<()> {
        let host = TestHost::new().await?;
        let (_serving, http, config) = host.served().await?;
        let clients = Clients::new(http, config);
        let dropped = device(&clients, "laptop").await?;
        linked(&host, "laptop", true).await?;
        dropped.abort();
        linked(&host, "laptop", false).await?;
        let live = device(&clients, "laptop").await?;
        linked(&host, "laptop", true).await?;
        // A stopping host ends the stream, which is how the device learns.
        drop(host);
        tokio::time::timeout(std::time::Duration::from_secs(5), live).await??;
        Ok(())
    }

    #[tokio::test]
    async fn switching_active_device_delivers_audio_stop_to_previous_subscriber() -> Result<()> {
        let host = TestHost::new().await?;
        let (_serving, http, config) = host.served().await?;
        let clients = Clients::new(http.clone(), config.clone());
        let voice = w::VoiceServiceClient::new(http, config);
        let mut links = Vec::new();
        for dev in ["dev-a", "dev-b"] {
            links.push(device(&clients, dev).await?);
            linked(&host, dev, true).await?;
        }
        clients
            .activate(w::ActivationRequest {
                device_id: "dev-a".into(),
                companion_id: "ene".into(),
                ..Default::default()
            })
            .await?;
        let mut output_a = voice
            .output(w::AudioSubscription {
                device_id: "dev-a".into(),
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
        assert!(matches!(
            received.event,
            Some(w::audio_output::Event::Stop(_))
        ));
        assert_eq!(received.companion_id, "ene");
        drop(output_a);
        links.iter().for_each(tokio::task::JoinHandle::abort);
        Ok(())
    }
}
