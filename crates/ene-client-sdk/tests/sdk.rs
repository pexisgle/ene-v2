#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on fake host setup failure"
)]

//! Behavior tests for the SDK's public functions against a local fake host.
//! Round trips the real host's end-to-end tests (`apps/ene-host/tests/`)
//! already drive — health, pairing, chat, history, settings, backup, plugins,
//! blobs, the control hello, welcome and ping — are not repeated here.

use std::future::Future;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ene_client_sdk::control::{
    ControlAuthMode, ControlClose, ControlConfig, ControlConnectOptions, ControlEvent,
    ControlSession,
};
use ene_client_sdk::http::{HostHttpClient, SdkError};
use ene_domain::id::{ClientId, CompanionId, TurnId};
use ene_domain::types::{ClientRole, ErrorReason};
use ene_protocol::control::{
    ClientControlFrame, ClientControlMessage, ClientUpdatePayload, ErrorPayload, HelloPayload,
    ReplyPayload, ServerControlMessage, TurnDeltaPayload, WelcomePayload,
};
use ene_protocol::envelope::{ControlCloseCode, PROTOCOL_VERSION, RawEnvelope};
use ene_protocol::http::{
    CreatePairingRequest, CreatePairingResponse, ErrorResponse, RedeemPairingRequest,
    RedeemPairingResponse, SkillDeleteQuery,
};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use url::Url;

const TOKEN: &str = "secret-token";

/// A running fake host; dropping it stops the server.
struct TestHost {
    base_url: Url,
    handle: JoinHandle<()>,
}

impl TestHost {
    async fn spawn(router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let handle =
            tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
        let base_url = format!("http://{addr}").parse().expect("base url");
        Self { base_url, handle }
    }
}

impl Drop for TestHost {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn payload(reason: ErrorReason, message: &str) -> ErrorPayload {
    ErrorPayload {
        reason,
        message: message.to_owned(),
        field: None,
        supported_versions: None,
    }
}

fn error_response(status: StatusCode, error: ErrorPayload) -> Response {
    let body = ErrorResponse { error };
    (status, Json(body)).into_response()
}

// --- HTTP -----------------------------------------------------------------

/// The `Authorization` headers the fake host saw, in order.
type SeenAuth = Arc<Mutex<Vec<Option<String>>>>;

async fn record_auth(State(seen): State<SeenAuth>, headers: HeaderMap) -> Response {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    seen.lock().expect("auth lock").push(auth);
    StatusCode::NO_CONTENT.into_response()
}

#[tokio::test]
async fn http_sends_the_bearer_token_and_none_when_it_is_missing() {
    let seen: SeenAuth = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route("/v1/pairings/{id}", delete(record_auth))
        .with_state(seen.clone());
    let host = TestHost::spawn(router).await;

    let with_token = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));
    with_token.cancel_pairing("pair_1").await.expect("token");
    let anonymous = HostHttpClient::new(host.base_url.clone(), None);
    anonymous.cancel_pairing("pair_1").await.expect("none");

    let seen = seen.lock().expect("auth lock");
    assert_eq!(seen.as_slice(), [Some(format!("Bearer {TOKEN}")), None]);
}

async fn typed_refusal() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        payload(ErrorReason::Unauthorized, "bad token"),
    )
}

async fn untyped_refusal() -> Response {
    (StatusCode::BAD_GATEWAY, "not an ErrorResponse").into_response()
}

#[tokio::test]
async fn http_decodes_typed_errors_and_still_errors_on_untyped_bodies() {
    let router = Router::new()
        .route("/v1/clients", get(typed_refusal))
        .route("/v1/health", get(untyped_refusal));
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    let error = client.list_clients().await.expect_err("typed refusal");
    match error {
        SdkError::Http { status, error } => {
            assert_eq!(status, 401);
            assert_eq!(error.reason, ErrorReason::Unauthorized);
            assert_eq!(error.message, "bad token");
        }
        other => panic!("expected SdkError::Http, got {other:?}"),
    }

    // A body that is not the typed shape still fails, keeping the status.
    let error = client.health().await.expect_err("untyped refusal");
    match error {
        SdkError::Protocol(message) => {
            let text = message.to_string();
            assert!(text.contains("502"), "got {text}");
        }
        other => panic!("expected SdkError::Protocol, got {other:?}"),
    }
}

/// The request paths the fake host saw, in order.
type SeenPaths = Arc<Mutex<Vec<String>>>;

async fn record_path(State(seen): State<SeenPaths>, uri: Uri) -> StatusCode {
    seen.lock().expect("path lock").push(uri.path().to_owned());
    StatusCode::NO_CONTENT
}

#[tokio::test]
async fn http_keeps_a_path_parameter_one_encoded_segment() {
    let seen: SeenPaths = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route("/v1/skills/{name}", delete(record_path))
        .with_state(seen.clone());
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    // A name holding the syntax of a path, a query and a fragment still
    // addresses exactly one segment of the endpoint it belongs to.
    client
        .delete_skill("a/b?c#d e", &SkillDeleteQuery::default())
        .await
        .expect("a name with path syntax");

    let seen = seen.lock().expect("path lock");
    assert_eq!(seen.as_slice(), ["/v1/skills/a%2Fb%3Fc%23d%20e"]);
}

async fn pairing_handler(Json(request): Json<CreatePairingRequest>) -> Response {
    let response = CreatePairingResponse {
        pairing_id: "pair_1".to_owned(),
        code: "123456".to_owned(),
        roles: request.roles.clone(),
        expires_at: "2026-01-01T00:10:00Z".to_owned(),
    };
    Json(response).into_response()
}

async fn redeem_handler(Json(request): Json<RedeemPairingRequest>) -> Response {
    let response = RedeemPairingResponse {
        client_id: request.client_id.clone(),
        roles: vec![ClientRole::Presence],
        token: TOKEN.to_owned(),
    };
    Json(response).into_response()
}

#[tokio::test]
async fn pairing_issues_a_one_time_code_and_redeems_it_for_a_token() {
    let router = Router::new()
        .route("/v1/pairings", post(pairing_handler))
        .route("/v1/pairings/redeem", post(redeem_handler));
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), None);

    let request = CreatePairingRequest {
        roles: vec![ClientRole::Presence],
        label: Some("Test PC".to_owned()),
    };
    let response = client.create_pairing(&request).await.expect("pairing");
    assert_eq!(response.pairing_id, "pair_1");
    assert_eq!(response.code, "123456");
    assert_eq!(response.roles, vec![ClientRole::Presence]);

    let redeem = RedeemPairingRequest {
        code: response.code.clone(),
        client_id: ClientId::from("desk-01"),
        label: "Test PC".to_owned(),
    };
    let redeemed = client.redeem_pairing(&redeem).await.expect("redeem");
    assert_eq!(redeemed.client_id, ClientId::from("desk-01"));
    assert_eq!(redeemed.roles, vec![ClientRole::Presence]);
    assert_eq!(redeemed.token, TOKEN);
}

// --- Control WS ------------------------------------------------------------

/// Serves the Control WS, running `session` on each connection.
fn control_router<F, Fut>(session: F) -> Router
where
    F: Fn(WebSocket) -> Fut + Copy + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    Router::new().route(
        "/v1/ws/control",
        get(move |ws: WebSocketUpgrade| async move { ws.on_upgrade(session) }),
    )
}

/// Sends one server frame as JSON text.
async fn send_control(socket: &mut WebSocket, message: &ServerControlMessage) {
    let envelope = message.to_envelope(None).expect("envelope");
    let text = serde_json::to_string(&envelope).expect("json");
    socket.send(Message::Text(text.into())).await.expect("send");
}

/// Reads the first frame, which must be the `hello`.
async fn read_hello(socket: &mut WebSocket) -> bool {
    let Some(Ok(Message::Text(text))) = socket.recv().await else {
        return false;
    };
    let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
    let Ok(message) = ClientControlMessage::from_envelope(envelope) else {
        return false;
    };
    matches!(message, ClientControlMessage::Hello(_))
}

fn control_config(base_url: &Url) -> ControlConfig {
    ControlConfig {
        base_url: base_url.clone(),
        token: TOKEN.to_owned(),
        client_id: ClientId::from("desk-01"),
        label: "Test PC".to_owned(),
        presence: None,
        node: None,
    }
}

fn welcome() -> ServerControlMessage {
    ServerControlMessage::Welcome(WelcomePayload {
        session_id: "sess_1".to_owned(),
        supported_versions: vec![PROTOCOL_VERSION],
    })
}

#[tokio::test]
async fn control_error_frame_before_welcome_is_a_typed_error() {
    async fn session(mut socket: WebSocket) {
        if !read_hello(&mut socket).await {
            return;
        }
        let error = ServerControlMessage::Error(payload(ErrorReason::Unauthorized, "bad token"));
        send_control(&mut socket, &error).await;
    }
    let host = TestHost::spawn(control_router(session)).await;

    let config = control_config(&host.base_url);
    let error = ControlSession::connect(&config).await.expect_err("refused");
    let remote = error.remote_error().expect("a typed remote error");
    assert_eq!(remote.reason, ErrorReason::Unauthorized);
    assert_eq!(remote.message, "bad token");
}

#[tokio::test]
async fn control_refuses_a_protocol_version_it_does_not_speak() {
    async fn session(mut socket: WebSocket) {
        if !read_hello(&mut socket).await {
            return;
        }
        let welcome = ServerControlMessage::Welcome(WelcomePayload {
            session_id: "sess_1".to_owned(),
            supported_versions: vec![PROTOCOL_VERSION + 1],
        });
        send_control(&mut socket, &welcome).await;
    }
    let host = TestHost::spawn(control_router(session)).await;

    let config = control_config(&host.base_url);
    let error = ControlSession::connect(&config).await.expect_err("refused");
    match error {
        SdkError::Protocol(message) => {
            let expected = format!("this SDK speaks {PROTOCOL_VERSION}");
            assert!(message.to_string().contains(&expected), "got {message}");
        }
        other => panic!("expected SdkError::Protocol, got {other:?}"),
    }
}

#[tokio::test]
async fn control_rejects_an_unexpected_binary_frame() {
    async fn session(mut socket: WebSocket) {
        if !read_hello(&mut socket).await {
            return;
        }
        send_control(&mut socket, &welcome()).await;
        let frame = Message::Binary(vec![1_u8, 2, 3].into());
        socket.send(frame).await.expect("binary");
    }
    let host = TestHost::spawn(control_router(session)).await;

    let config = control_config(&host.base_url);
    let mut session = ControlSession::connect(&config).await.expect("connect");
    let error = session.recv().await.expect_err("binary refused");
    match error {
        SdkError::Protocol(message) => {
            let text = message.to_string();
            assert!(text.contains("binary frame"), "got {text}");
        }
        other => panic!("expected SdkError::Protocol, got {other:?}"),
    }
}

#[tokio::test]
async fn control_reply_frames_correlate_by_id() {
    async fn session(mut socket: WebSocket) {
        if !read_hello(&mut socket).await {
            return;
        }
        send_control(&mut socket, &welcome()).await;
        while let Some(Ok(Message::Text(text))) = socket.recv().await {
            let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
            let Some(id) = envelope.id else { continue };
            let reply = ServerControlMessage::Reply(ReplyPayload::ok())
                .to_envelope(Some(id))
                .expect("envelope");
            let text = serde_json::to_string(&reply).expect("json");
            socket.send(Message::Text(text.into())).await.expect("send");
        }
    }
    let host = TestHost::spawn(control_router(session)).await;
    let config = control_config(&host.base_url);
    let mut session = ControlSession::connect(&config).await.expect("connect");

    let update = ClientControlMessage::ClientUpdate(ClientUpdatePayload::default());
    session
        .send(&update, Some("msg_1".to_owned()))
        .await
        .expect("send");
    let (envelope, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(envelope.id.as_deref(), Some("msg_1"));
    let ServerControlMessage::Reply(reply) = message else {
        panic!("expected a reply, got {message:?}");
    };
    assert!(reply.ok);
    assert!(reply.error.is_none());
}

// --- Control WS: auth modes, typed closes, requests, split -------------------

/// The upgrade headers the fake host saw, in order.
type SeenHeaders = Arc<Mutex<Vec<HeaderMap>>>;

/// Serves the Control WS, recording each upgrade's headers and running
/// `session` on each connection. Unlike [`control_router`], the session may
/// hold shared state (`Clone`, not just `Copy`).
fn control_router_recording<F, Fut>(seen: SeenHeaders, session: F) -> Router
where
    F: Fn(WebSocket) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    Router::new().route(
        "/v1/ws/control",
        get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
            let seen = seen.clone();
            let session = session.clone();
            async move {
                seen.lock().expect("headers lock").push(headers);
                ws.on_upgrade(session)
            }
        }),
    )
}

/// Reads the first frame and returns its `hello` payload.
async fn read_hello_payload(socket: &mut WebSocket) -> Option<HelloPayload> {
    let Some(Ok(Message::Text(text))) = socket.recv().await else {
        return None;
    };
    let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
    let Ok(ClientControlMessage::Hello(hello)) = ClientControlMessage::from_envelope(envelope)
    else {
        return None;
    };
    Some(hello)
}

#[tokio::test]
async fn control_hello_only_auth_skips_the_upgrade_header() {
    // The `hello.auth.token` values the fake host saw, in order.
    let seen_tokens: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_headers: SeenHeaders = Arc::new(Mutex::new(Vec::new()));

    let tokens = seen_tokens.clone();
    let session = move |mut socket: WebSocket| {
        let tokens = tokens.clone();
        async move {
            let hello = read_hello_payload(&mut socket).await.expect("hello");
            tokens
                .lock()
                .expect("tokens lock")
                .push(hello.auth.map(|auth| auth.token));
            send_control(&mut socket, &welcome()).await;
        }
    };
    let host = TestHost::spawn(control_router_recording(seen_headers.clone(), session)).await;
    let config = control_config(&host.base_url);

    // HelloOnly: no `Authorization` header on the upgrade; the token travels
    // in `hello.auth` alone.
    let options = ControlConnectOptions::default().with_auth_mode(ControlAuthMode::HelloOnly);
    let hello_only = ControlSession::connect_with_options(&config, &options)
        .await
        .expect("hello-only connect");
    assert_eq!(hello_only.session_id(), "sess_1");

    // The default mode still sends the Bearer header and the hello token.
    let default = ControlSession::connect(&config)
        .await
        .expect("default connect");
    assert_eq!(default.session_id(), "sess_1");

    let headers = seen_headers.lock().expect("headers lock");
    let auth: Vec<Option<String>> = headers
        .iter()
        .map(|headers| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(auth, [None, Some(format!("Bearer {TOKEN}"))]);

    let tokens = seen_tokens.lock().expect("tokens lock");
    assert_eq!(
        tokens.as_slice(),
        [Some(TOKEN.to_owned()), Some(TOKEN.to_owned())]
    );
}

#[tokio::test]
async fn control_connect_with_options_uses_the_callers_client() {
    let seen_headers: SeenHeaders = Arc::new(Mutex::new(Vec::new()));
    let session = |mut socket: WebSocket| async move {
        if !read_hello(&mut socket).await {
            return;
        }
        send_control(&mut socket, &welcome()).await;
    };
    let host = TestHost::spawn(control_router_recording(seen_headers.clone(), session)).await;

    // A caller-supplied client carries its own default headers onto the upgrade.
    let mut default_headers = reqwest::header::HeaderMap::new();
    default_headers.insert(
        "x-sdk-test",
        reqwest::header::HeaderValue::from_static("custom-client"),
    );
    let client = reqwest::Client::builder()
        .default_headers(default_headers)
        .http1_only()
        .build()
        .expect("client");
    let options = ControlConnectOptions::default().with_client(client);
    let config = control_config(&host.base_url);
    ControlSession::connect_with_options(&config, &options)
        .await
        .expect("connect with a custom client");

    let headers = seen_headers.lock().expect("headers lock");
    let seen = headers
        .first()
        .and_then(|headers| headers.get("x-sdk-test"))
        .and_then(|value| value.to_str().ok());
    assert_eq!(seen, Some("custom-client"));
}

#[test]
fn control_close_resolves_known_codes_and_the_reconnect_policy() {
    let unauthorized = ControlClose::from_raw(4001, "no".to_owned());
    assert_eq!(unauthorized.known, Some(ControlCloseCode::Unauthorized));
    assert!(!unauthorized.should_reconnect());

    let lagged = ControlClose::from_raw(4009, "slow".to_owned());
    assert_eq!(lagged.known, Some(ControlCloseCode::Lagged));
    assert!(lagged.should_reconnect());

    // 1000 is a normal close: undocumented in the close-code table, and never
    // a reason to reconnect.
    let normal = ControlClose::from_raw(1000, String::new());
    assert_eq!(normal.known, None);
    assert!(!normal.should_reconnect());

    // An undocumented code reconnects.
    let undocumented = ControlClose::from_raw(4000, String::new());
    assert_eq!(undocumented.known, None);
    assert!(undocumented.should_reconnect());
}

#[tokio::test]
async fn control_recv_event_surfaces_the_typed_close() {
    for (code, reason, known, reconnect) in [
        (
            4001_u16,
            "unauthorized",
            Some(ControlCloseCode::Unauthorized),
            false,
        ),
        (4009, "lagged", Some(ControlCloseCode::Lagged), true),
        (1000, "done", None, false),
    ] {
        let session = move |mut socket: WebSocket| async move {
            if !read_hello(&mut socket).await {
                return;
            }
            send_control(&mut socket, &welcome()).await;
            let frame = CloseFrame {
                code,
                reason: reason.into(),
            };
            socket
                .send(Message::Close(Some(frame)))
                .await
                .expect("close");
        };
        let host = TestHost::spawn(control_router(session)).await;
        let config = control_config(&host.base_url);
        let mut session = ControlSession::connect(&config).await.expect("connect");

        let event = session.recv_event().await.expect("close event");
        let close = match event {
            ControlEvent::Closed(Some(close)) => close,
            other => panic!("expected a typed close, got {other:?}"),
        };
        assert_eq!(close.code, code, "{reason}");
        assert_eq!(close.known, known, "{reason}");
        assert_eq!(close.reason, reason, "{reason}");
        assert_eq!(close.should_reconnect(), reconnect, "{reason}");
    }
}

#[tokio::test]
async fn control_request_correlates_a_uuid_and_buffers_notifications() {
    // The correlation ids the fake host saw, in order.
    let seen_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_headers: SeenHeaders = Arc::new(Mutex::new(Vec::new()));

    let ids = seen_ids.clone();
    let session = move |mut socket: WebSocket| {
        let ids = ids.clone();
        async move {
            if !read_hello(&mut socket).await {
                return;
            }
            send_control(&mut socket, &welcome()).await;
            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
                let Some(id) = envelope.id else { continue };
                ids.lock().expect("ids lock").push(id.clone());
                // A host notification arrives before the reply.
                let delta = ServerControlMessage::TurnDelta(TurnDeltaPayload {
                    companion_id: CompanionId::from("ene"),
                    turn_id: TurnId::from("turn_1"),
                    origin_utterance_id: None,
                    text: "hi".to_owned(),
                    cleared: false,
                });
                send_control(&mut socket, &delta).await;
                let reply = ServerControlMessage::Reply(ReplyPayload::ok())
                    .to_envelope(Some(id))
                    .expect("envelope");
                let text = serde_json::to_string(&reply).expect("json");
                socket.send(Message::Text(text.into())).await.expect("send");
            }
        }
    };
    let host = TestHost::spawn(control_router_recording(seen_headers, session)).await;
    let config = control_config(&host.base_url);
    let mut session = ControlSession::connect(&config).await.expect("connect");

    let update = ClientControlMessage::ClientUpdate(ClientUpdatePayload::default());
    let (reply, buffered) = session.request(&update).await.expect("request");
    assert!(reply.ok);
    assert_eq!(buffered.len(), 1);
    match &buffered[0].message {
        ServerControlMessage::TurnDelta(delta) => assert_eq!(delta.text, "hi"),
        other => panic!("expected a buffered turn.delta, got {other:?}"),
    }

    // The correlation id is a fresh UUIDv7.
    let ids = seen_ids.lock().expect("ids lock");
    let id = ids.first().expect("one request id");
    let parsed = uuid::Uuid::parse_str(id).expect("a UUID correlation id");
    assert_eq!(parsed.get_version_num(), 7);
}

#[tokio::test]
async fn control_request_fails_when_the_socket_closes_before_the_reply() {
    let session = |mut socket: WebSocket| async move {
        if !read_hello(&mut socket).await {
            return;
        }
        send_control(&mut socket, &welcome()).await;
        // Read the request, then close without replying.
        drop(socket.recv().await);
        let frame = CloseFrame {
            code: 1012,
            reason: "restart".into(),
        };
        socket
            .send(Message::Close(Some(frame)))
            .await
            .expect("close");
    };
    let host = TestHost::spawn(control_router(session)).await;
    let config = control_config(&host.base_url);
    let mut session = ControlSession::connect(&config).await.expect("connect");

    let update = ClientControlMessage::ClientUpdate(ClientUpdatePayload::default());
    let error = session.request(&update).await.expect_err("no reply");
    match error {
        SdkError::Protocol(message) => {
            let text = message.to_string();
            assert!(text.contains("closed before the reply"), "got {text}");
        }
        other => panic!("expected SdkError::Protocol, got {other:?}"),
    }
}

#[tokio::test]
async fn control_split_sends_and_receives_concurrently() {
    // The fake host answers every frame that carries an id with a reply.
    async fn session(mut socket: WebSocket) {
        if !read_hello(&mut socket).await {
            return;
        }
        send_control(&mut socket, &welcome()).await;
        while let Some(Ok(message)) = socket.recv().await {
            match message {
                Message::Text(text) => {
                    let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
                    let Some(id) = envelope.id else { continue };
                    let reply = ServerControlMessage::Reply(ReplyPayload::ok())
                        .to_envelope(Some(id))
                        .expect("envelope");
                    let text = serde_json::to_string(&reply).expect("json");
                    socket.send(Message::Text(text.into())).await.expect("send");
                }
                Message::Close(_) => {
                    // One more read flushes the transport's automatic close
                    // reply, completing the handshake before the socket drops.
                    drop(socket.recv().await);
                    break;
                }
                _ => {}
            }
        }
    }
    let host = TestHost::spawn(control_router(session)).await;
    let config = control_config(&host.base_url);
    let session = ControlSession::connect(&config).await.expect("connect");
    let (mut sender, mut receiver) = session.split();

    // Both halves keep the welcome.
    assert_eq!(sender.session_id(), "sess_1");
    assert_eq!(receiver.session_id(), "sess_1");
    assert_eq!(sender.welcome(), receiver.welcome());

    // A send_frame / recv_frame round trip across the halves.
    let frame = ClientControlFrame {
        v: PROTOCOL_VERSION,
        id: Some("frame_1".to_owned()),
        message: ClientControlMessage::ClientUpdate(ClientUpdatePayload::default()),
    };
    sender.send_frame(&frame).await.expect("send_frame");
    let reply = receiver
        .recv_frame()
        .await
        .expect("recv_frame")
        .expect("still open");
    assert_eq!(reply.id.as_deref(), Some("frame_1"));
    match reply.message {
        ServerControlMessage::Reply(payload) => assert!(payload.ok),
        other => panic!("expected a reply, got {other:?}"),
    }

    // Sending on one half while receiving on the other, concurrently.
    let update = ClientControlMessage::ClientUpdate(ClientUpdatePayload::default());
    let send = async { sender.send(&update, Some("msg_2".to_owned())).await };
    let recv = async { receiver.recv_event().await };
    let (sent, event) = tokio::join!(send, recv);
    sent.expect("send on the sender half");
    let event = event.expect("recv on the receiver half");
    let ControlEvent::Frame { envelope, message } = event else {
        panic!("expected a frame event, got {event:?}");
    };
    assert_eq!(envelope.id.as_deref(), Some("msg_2"));
    assert!(matches!(message, ServerControlMessage::Reply(_)));

    // The receiver also surfaces the close the sender initiates: the host's
    // transport echoes the normal (1000) code back.
    sender.close().await.expect("close");
    let event = receiver.recv_event().await.expect("close event");
    let close = match event {
        ControlEvent::Closed(Some(close)) => close,
        other => panic!("expected a typed close, got {other:?}"),
    };
    assert_eq!(close.code, 1000);
    assert!(!close.should_reconnect());
}
