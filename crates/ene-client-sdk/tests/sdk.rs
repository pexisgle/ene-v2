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
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ene_client_sdk::control::{ControlConfig, ControlSession};
use ene_client_sdk::http::{HostHttpClient, SdkError};
use ene_domain::id::ClientId;
use ene_domain::types::{ClientRole, ErrorReason};
use ene_protocol::control::{
    ClientControlMessage, ClientUpdatePayload, ErrorPayload, ReplyPayload, ServerControlMessage,
    WelcomePayload,
};
use ene_protocol::envelope::{PROTOCOL_VERSION, RawEnvelope};
use ene_protocol::http::{
    CreatePairingRequest, CreatePairingResponse, ErrorResponse, RedeemPairingRequest,
    RedeemPairingResponse,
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
