#![forbid(unsafe_code)]
// Test helpers may panic on a broken test host: `expect`/`unwrap` are fine
// inside tests (the workspace clippy.toml only exempts `#[test]` bodies
// themselves, so the allowance is restated for this file's helpers).
#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Behavior tests for the HTTP, Control WS and Voice WS clients, run against
//! a local axum host that speaks just enough of `docs/api.md` to answer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ene_client_sdk::control::{ControlConfig, ControlSession};
use ene_client_sdk::http::{HostHttpClient, SdkError};
use ene_client_sdk::voice::{VoiceFrame, VoiceSession};
use ene_domain::id::{BlobId, ClientId, UtteranceId};
use ene_domain::types::ErrorReason;
use ene_protocol::control::{
    ClientControlMessage, ErrorPayload, HelloPayload, ServerControlMessage, WelcomeMode,
    WelcomePayload,
};
use ene_protocol::envelope::RawEnvelope;
use ene_protocol::http::{ChatSendRequest, ChatSendResponse, ErrorResponse, HealthResponse};
use ene_protocol::voice::{
    ClientVoiceMessage, ServerVoiceMessage, VoiceBinaryHeader, VoiceEndPayload, VoiceFormat,
    VoiceHelloPayload, VoiceTranscriptPayload, VoiceWelcomePayload,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use url::Url;

const TOKEN: &str = "secret-token";

/// A running test host; dropping it stops the server.
struct TestHost {
    base_url: Url,
    handle: JoinHandle<()>,
}

impl TestHost {
    async fn spawn(router: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        Self {
            base_url: format!("http://{addr}").parse().expect("base url"),
            handle,
        }
    }
}

impl Drop for TestHost {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn error_response(status: StatusCode, reason: ErrorReason, message: &str) -> Response {
    let body = ErrorResponse {
        error: ErrorPayload {
            reason,
            message: message.to_owned(),
            field: None,
            supported_versions: None,
        },
    };
    (status, Json(body)).into_response()
}

/// Whether the request carries the expected Bearer token.
fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some(format!("Bearer {TOKEN}").as_str())
}

// --- HTTP -----------------------------------------------------------------

async fn health_handler() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_owned(),
        version: "0.1.0".to_owned(),
        supported_versions: vec![1],
    })
}

async fn clients_handler(headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    Json(serde_json::json!({
        "clients": [{
            "client_id": "desk-01",
            "label": "Test PC",
            "roles": ["presence"],
            "paired_at": "2026-01-01T00:00:00Z",
            "revision": 1
        }]
    }))
    .into_response()
}

async fn chat_send_handler(headers: HeaderMap, Json(request): Json<ChatSendRequest>) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    assert_eq!(request.text, "hello there");
    (
        StatusCode::ACCEPTED,
        Json(ChatSendResponse {
            utterance_id: UtteranceId::from("utt_1"),
        }),
    )
        .into_response()
}

/// The blobs the test host holds, by id, with their content type.
type BlobStore = Arc<Mutex<HashMap<String, (String, Vec<u8>)>>>;

async fn blob_upload_handler(
    State(blobs): State<BlobStore>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    blobs
        .lock()
        .expect("blobs lock")
        .insert("blob_1".to_owned(), (content_type, body.to_vec()));
    Json(serde_json::json!({
        "blob_id": "blob_1",
        "expires_at": "2026-01-01T01:00:00Z"
    }))
    .into_response()
}

async fn blob_download_handler(State(blobs): State<BlobStore>, Path(id): Path<String>) -> Response {
    let store = blobs.lock().expect("blobs lock");
    match store.get(&id) {
        Some((content_type, bytes)) => (
            [(header::CONTENT_TYPE, content_type.as_str())],
            bytes.clone(),
        )
            .into_response(),
        None => error_response(StatusCode::NOT_FOUND, ErrorReason::NotFound, "no such blob"),
    }
}

#[tokio::test]
async fn http_sends_the_bearer_token_and_decodes_typed_errors() {
    let router = Router::new()
        .route("/v1/health", get(health_handler))
        .route("/v1/clients", get(clients_handler));
    let host = TestHost::spawn(router).await;

    // No token: the host's typed refusal decodes into `SdkError::Http`.
    let anonymous = HostHttpClient::new(host.base_url.clone(), None);
    let error = anonymous
        .list_clients()
        .await
        .expect_err("the host refuses an anonymous request");
    match error {
        SdkError::Http { status, error } => {
            assert_eq!(status, 401);
            assert_eq!(error.reason, ErrorReason::Unauthorized);
            assert_eq!(error.message, "bad token");
        }
        other => panic!("expected SdkError::Http, got {other:?}"),
    }

    // With the token the same endpoint answers, and health needs no token.
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));
    let clients = client.list_clients().await.expect("list clients");
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].client_id, ClientId::from("desk-01"));
    let health = anonymous.health().await.expect("health");
    assert_eq!(health.status, "ok");
    assert_eq!(health.supported_versions, vec![1]);
}

#[tokio::test]
async fn http_json_and_blob_bodies_round_trip() {
    let blobs: BlobStore = Arc::new(Mutex::new(HashMap::new()));
    let router = Router::new()
        .route("/v1/chat/send", post(chat_send_handler))
        .route("/v1/blobs", post(blob_upload_handler))
        .route("/v1/blobs/{id}", get(blob_download_handler))
        .with_state(blobs);
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    let answer = client
        .send_chat(&ChatSendRequest {
            message_id: "msg_1".to_owned(),
            text: "hello there".to_owned(),
            companion_id: None,
            attachments: Vec::new(),
            blob_ids: Vec::new(),
        })
        .await
        .expect("send chat");
    assert_eq!(answer.utterance_id, UtteranceId::from("utt_1"));

    let upload = client
        .upload_blob(b"png-bytes".to_vec(), "image/png")
        .await
        .expect("upload blob");
    assert_eq!(upload.blob_id, BlobId::from("blob_1"));
    let downloaded = client
        .download_blob(&BlobId::from("blob_1"))
        .await
        .expect("download blob");
    assert_eq!(downloaded, b"png-bytes".to_vec());

    let missing = client
        .download_blob(&BlobId::from("blob_nope"))
        .await
        .expect_err("a missing blob is a typed 404");
    assert!(matches!(missing, SdkError::Http { status: 404, .. }));
}

// --- Control WS ------------------------------------------------------------

/// The hellos the test host received, so tests can assert on them.
struct ControlState {
    hellos: mpsc::Sender<HelloPayload>,
}

async fn send_control(socket: &mut WebSocket, message: &ServerControlMessage, seq: Option<u64>) {
    let envelope = message.to_envelope(None, seq).expect("envelope");
    let text = serde_json::to_string(&envelope).expect("json");
    socket.send(Message::Text(text.into())).await.expect("send");
}

/// Reads the first frame, which must be the `hello`.
async fn read_hello(socket: &mut WebSocket) -> Option<HelloPayload> {
    let Some(Ok(Message::Text(text))) = socket.recv().await else {
        return None;
    };
    let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
    match ClientControlMessage::from_envelope(envelope).expect("control message") {
        ClientControlMessage::Hello(hello) => Some(hello),
        other => panic!("expected hello, got {other:?}"),
    }
}

/// The full-featured test session: welcome, two sequenced frames on a fresh
/// connect, then `ping` answered with a sequenced `pong`.
async fn control_session(mut socket: WebSocket, state: Arc<ControlState>) {
    let Some(hello) = read_hello(&mut socket).await else {
        return;
    };
    let resumed = hello.session_id.is_some();
    state.hellos.send(hello.clone()).await.expect("hello");
    send_control(
        &mut socket,
        &ServerControlMessage::Welcome(WelcomePayload {
            session_id: hello
                .session_id
                .clone()
                .unwrap_or_else(|| "sess_1".to_owned()),
            mode: if resumed {
                WelcomeMode::Resumed
            } else {
                WelcomeMode::Snapshot
            },
            supported_versions: vec![1],
        }),
        None,
    )
    .await;
    if !resumed {
        send_control(
            &mut socket,
            &ServerControlMessage::StateGuard {
                interaction_pending: false,
            },
            Some(1),
        )
        .await;
        send_control(
            &mut socket,
            &ServerControlMessage::StateGuard {
                interaction_pending: true,
            },
            Some(2),
        )
        .await;
    }
    let mut seq = 3_u64;
    while let Some(Ok(message)) = socket.recv().await {
        match message {
            Message::Text(text) => {
                let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
                if envelope.kind == "ping" {
                    send_control(&mut socket, &ServerControlMessage::Pong, Some(seq)).await;
                    seq += 1;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

async fn control_handler(
    State(state): State<Arc<ControlState>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| control_session(socket, state))
}

fn control_config(base_url: &Url) -> ControlConfig {
    ControlConfig {
        base_url: base_url.clone(),
        token: TOKEN.to_owned(),
        client_id: ClientId::from("desk-01"),
        label: "Test PC".to_owned(),
        watch_kinds: vec!["window.focus".to_owned()],
        presence: None,
        node: None,
    }
}

#[tokio::test]
async fn control_hello_welcome_seq_tracking_and_resume() {
    let (tx, mut rx) = mpsc::channel(8);
    let router = Router::new()
        .route("/v1/ws/control", get(control_handler))
        .with_state(Arc::new(ControlState { hellos: tx }));
    let host = TestHost::spawn(router).await;
    let config = control_config(&host.base_url);

    let mut session = ControlSession::connect(&config).await.expect("connect");
    assert_eq!(session.session_id(), "sess_1");
    assert_eq!(session.welcome().mode, WelcomeMode::Snapshot);
    assert_eq!(session.last_seq(), None);

    let hello = rx.recv().await.expect("the host saw the hello");
    assert_eq!(hello.auth.expect("auth").token, TOKEN);
    assert_eq!(hello.client_id, ClientId::from("desk-01"));
    assert_eq!(hello.watch_kinds, vec!["window.focus".to_owned()]);

    // The two sequenced frames advance `last_seq`.
    let (envelope, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(envelope.seq, Some(1));
    assert_eq!(
        message,
        ServerControlMessage::StateGuard {
            interaction_pending: false
        }
    );
    assert_eq!(session.last_seq(), Some(1));
    let (envelope, _) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(envelope.seq, Some(2));
    assert_eq!(session.last_seq(), Some(2));

    // ping -> pong, still tracked.
    session
        .send(&ClientControlMessage::Ping, None)
        .await
        .expect("send ping");
    let (envelope, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(message, ServerControlMessage::Pong);
    assert_eq!(envelope.seq, Some(3));
    assert_eq!(session.last_seq(), Some(3));

    let session_id = session.session_id().to_owned();
    session.close().await.expect("close");

    // Resume: the hello carries session_id + last_seq, the host answers
    // `resumed`, and the watermark survives.
    let resumed = ControlSession::resume(&config, &session_id, 3)
        .await
        .expect("resume");
    assert_eq!(resumed.welcome().mode, WelcomeMode::Resumed);
    assert_eq!(resumed.session_id(), "sess_1");
    assert_eq!(resumed.last_seq(), Some(3));
    let hello = rx.recv().await.expect("the host saw the resume hello");
    assert_eq!(hello.session_id.as_deref(), Some("sess_1"));
    assert_eq!(hello.last_seq, Some(3));
    resumed.close().await.expect("close");
}

/// A session that answers `hello` with an `error` frame.
async fn control_rejecting_session(mut socket: WebSocket) {
    if read_hello(&mut socket).await.is_none() {
        return;
    }
    send_control(
        &mut socket,
        &ServerControlMessage::Error(ErrorPayload {
            reason: ErrorReason::Unauthorized,
            message: "bad token".to_owned(),
            field: None,
            supported_versions: None,
        }),
        None,
    )
    .await;
}

#[tokio::test]
async fn control_error_frame_is_a_typed_error() {
    let router = Router::new().route(
        "/v1/ws/control",
        get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(control_rejecting_session) }),
    );
    let host = TestHost::spawn(router).await;

    let error = ControlSession::connect(&control_config(&host.base_url))
        .await
        .expect_err("the host rejects the hello");
    let remote = error.remote_error().expect("a typed remote error");
    assert_eq!(remote.reason, ErrorReason::Unauthorized);
    assert_eq!(remote.message, "bad token");
}

/// A session that sends an unexpected binary frame right after `welcome`.
async fn control_binary_session(mut socket: WebSocket) {
    if read_hello(&mut socket).await.is_none() {
        return;
    }
    send_control(
        &mut socket,
        &ServerControlMessage::Welcome(WelcomePayload {
            session_id: "sess_1".to_owned(),
            mode: WelcomeMode::Snapshot,
            supported_versions: vec![1],
        }),
        None,
    )
    .await;
    socket
        .send(Message::Binary(vec![1_u8, 2, 3].into()))
        .await
        .expect("send binary");
}

#[tokio::test]
async fn control_rejects_unexpected_binary_frames() {
    let router = Router::new().route(
        "/v1/ws/control",
        get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(control_binary_session) }),
    );
    let host = TestHost::spawn(router).await;

    let mut session = ControlSession::connect(&control_config(&host.base_url))
        .await
        .expect("connect");
    let error = session
        .recv()
        .await
        .expect_err("a binary frame is a protocol violation");
    match error {
        SdkError::Protocol(message) => {
            assert!(message.to_string().contains("binary frame"));
        }
        other => panic!("expected SdkError::Protocol, got {other:?}"),
    }
}

// --- Voice WS --------------------------------------------------------------

struct VoiceState {
    hellos: mpsc::Sender<VoiceHelloPayload>,
}

async fn send_voice(socket: &mut WebSocket, message: &ServerVoiceMessage) {
    let envelope = message.to_envelope(None, None).expect("envelope");
    let text = serde_json::to_string(&envelope).expect("json");
    socket.send(Message::Text(text.into())).await.expect("send");
}

/// The test voice session: welcome, then echo audio chunks back and answer
/// `voice.end` with a final transcript.
async fn voice_session(mut socket: WebSocket, state: Arc<VoiceState>) {
    let Some(Ok(Message::Text(text))) = socket.recv().await else {
        return;
    };
    let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
    let ClientVoiceMessage::Hello(hello) =
        ClientVoiceMessage::from_envelope(envelope).expect("voice message")
    else {
        panic!("expected hello");
    };
    state.hellos.send(hello.clone()).await.expect("hello");
    send_voice(
        &mut socket,
        &ServerVoiceMessage::Welcome(VoiceWelcomePayload {
            session_id: hello.session_id.clone(),
            supported_versions: vec![1],
        }),
    )
    .await;
    while let Some(Ok(message)) = socket.recv().await {
        match message {
            Message::Text(text) => {
                let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
                if let Ok(ClientVoiceMessage::VoiceEnd(end)) =
                    ClientVoiceMessage::from_envelope(envelope)
                {
                    send_voice(
                        &mut socket,
                        &ServerVoiceMessage::VoiceTranscript(VoiceTranscriptPayload {
                            utterance_id: end.utterance_id,
                            text: "hello".to_owned(),
                            is_final: true,
                        }),
                    )
                    .await;
                }
            }
            Message::Binary(bytes) => {
                socket.send(Message::Binary(bytes)).await.expect("echo");
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

async fn voice_handler(
    State(state): State<Arc<VoiceState>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| voice_session(socket, state))
}

#[tokio::test]
async fn voice_hello_welcome_and_ev_audio_round_trip() {
    let (tx, mut rx) = mpsc::channel(4);
    let router = Router::new()
        .route("/v1/ws/voice", get(voice_handler))
        .with_state(Arc::new(VoiceState { hellos: tx }));
    let host = TestHost::spawn(router).await;

    let mut voice =
        VoiceSession::connect(&host.base_url, TOKEN, &ClientId::from("desk-01"), "sess_1")
            .await
            .expect("connect");
    assert_eq!(voice.welcome().session_id, "sess_1");
    assert_eq!(voice.welcome().supported_versions, vec![1]);

    let hello = rx.recv().await.expect("the host saw the hello");
    assert_eq!(hello.session_id, "sess_1");
    assert_eq!(hello.client_id, ClientId::from("desk-01"));
    assert_eq!(hello.auth.expect("auth").token, TOKEN);

    // JSON control round trip: voice.end answers a final transcript.
    let utterance_id = UtteranceId::new_uuid();
    voice
        .send(&ClientVoiceMessage::VoiceEnd(VoiceEndPayload {
            utterance_id: utterance_id.clone(),
        }))
        .await
        .expect("send voice.end");
    match voice.recv_frame().await.expect("recv").expect("frame") {
        VoiceFrame::Control(ServerVoiceMessage::VoiceTranscript(transcript)) => {
            assert_eq!(transcript.utterance_id, utterance_id);
            assert!(transcript.is_final);
        }
        other => panic!("expected a transcript, got {other:?}"),
    }

    // Binary round trip: the "EV"-headed audio chunk comes back unchanged.
    let header = VoiceBinaryHeader::new(VoiceFormat::PcmS16Le, [7_u8; 16], 0);
    voice
        .send_audio(&header, b"pcm-bytes")
        .await
        .expect("send audio");
    match voice.recv_frame().await.expect("recv").expect("frame") {
        VoiceFrame::Audio {
            header: echoed,
            payload,
        } => {
            assert_eq!(echoed, header);
            assert_eq!(echoed.format(), VoiceFormat::PcmS16Le);
            assert_eq!(payload, b"pcm-bytes".to_vec());
        }
        other => panic!("expected an audio frame, got {other:?}"),
    }
    voice.close().await.expect("close");
}
