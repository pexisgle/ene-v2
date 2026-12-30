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
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ene_client_sdk::control::{ControlConfig, ControlSession};
use ene_client_sdk::http::{HostHttpClient, SdkError, derive_pairing_sas};
use ene_client_sdk::voice::{VoiceFrame, VoiceSession};
use ene_domain::id::{
    BlobId, ClientId, CompanionId, InteractionId, MessageId, PluginId, UtteranceId,
};
use ene_domain::safety::{Attachment, StimulusKind};
use ene_domain::types::{ClientRole, ErrorReason, SpeakerKind, Urgency};
use ene_protocol::control::{
    ChatMessagePayload, ClientControlMessage, ClientUpdatePayload, ErrorPayload, HelloPayload,
    MessageCause, ReplyPayload, ServerControlMessage, StimulusInput, WelcomePayload,
};
use ene_protocol::envelope::RawEnvelope;
use ene_protocol::http::{
    BackupRequest, BackupResponse, ChatSendRequest, CreatePairingRequest, CreatePairingResponse,
    ErrorResponse, HealthResponse, HistoryQuery, HistoryResponse, HostSettingsView,
    InteractionAnswerRequest, PluginActionRequest, PutHostSettingsRequest, StimulusRequest,
};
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
    StatusCode::ACCEPTED.into_response()
}

async fn stimuli_handler(headers: HeaderMap, Json(request): Json<StimulusRequest>) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    assert_eq!(request.kind, StimulusKind::PresenceObservation);
    assert_eq!(request.input.urgency, Urgency::DropIfBusy);
    StatusCode::ACCEPTED.into_response()
}

async fn companion_call_handler(headers: HeaderMap, Path(companion_id): Path<String>) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    assert_eq!(companion_id, "ene");
    StatusCode::NO_CONTENT.into_response()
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
        .route("/v1/stimuli", post(stimuli_handler))
        .route(
            "/v1/companions/{companion_id}/call",
            post(companion_call_handler),
        )
        .route(
            "/v1/companions/{companion_id}/dismiss",
            post(companion_call_handler),
        )
        .route("/v1/blobs", post(blob_upload_handler))
        .route("/v1/blobs/{id}", get(blob_download_handler))
        .with_state(blobs);
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    client
        .send_chat(&ChatSendRequest {
            utterance_id: UtteranceId::from("utt_1"),
            text: "hello there".to_owned(),
            companion_id: None,
            attachments: Vec::new(),
            blob_ids: Vec::new(),
        })
        .await
        .expect("send chat");
    client
        .send_stimulus(&StimulusRequest {
            kind: StimulusKind::PresenceObservation,
            input: StimulusInput {
                urgency: Urgency::DropIfBusy,
                target_companion_id: Some(CompanionId::from("ene")),
                text: Some("エディターに切り替えた".to_owned()),
                watch_ids: Vec::new(),
                blob_ids: Vec::new(),
                local_only: false,
                app: Some("Code".to_owned()),
            },
        })
        .await
        .expect("send stimulus");
    client
        .call_companion(&CompanionId::from("ene"))
        .await
        .expect("call companion");
    client
        .dismiss_companion(&CompanionId::from("ene"))
        .await
        .expect("dismiss companion");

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

/// `GET /v1/history`: one page in the current `chat.message` shape, or
/// `410 Gone` when the `after` cursor is one the host no longer holds.
async fn history_handler(headers: HeaderMap, Query(query): Query<HistoryQuery>) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    if query.after.is_some() {
        return error_response(
            StatusCode::GONE,
            ErrorReason::CursorGone,
            "cursor no longer held; retake the snapshot",
        );
    }
    Json(HistoryResponse {
        messages: vec![ChatMessagePayload {
            id: MessageId::from("msg_1"),
            seq: 42,
            speaker_kind: SpeakerKind::Companion,
            companion_id: Some(CompanionId::from("ene")),
            speaker_name: Some("エネ".to_owned()),
            turn_id: None,
            cause: Some(MessageCause {
                kind: StimulusKind::ScheduleDue,
                label: "予定：水やり".to_owned(),
            }),
            origin_utterance_id: None,
            origin_client_id: None,
            witness_companion_ids: vec![CompanionId::from("ene")],
            input: None,
            text: "hello".to_owned(),
            attachments: vec![Attachment {
                name: "note.txt".to_owned(),
                content: "body".to_owned(),
            }],
            interrupted: true,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        }],
        next_before: None,
    })
    .into_response()
}

#[tokio::test]
async fn http_history_decodes_the_current_message_shape_and_410_cursor_gone() {
    let router = Router::new().route("/v1/history", get(history_handler));
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    // A page decodes the extended `chat.message` shape (cause, witnesses,
    // attachments, interrupted).
    let page = client
        .history(&HistoryQuery {
            companion_id: None,
            before: None,
            after: None,
            limit: 50,
        })
        .await
        .expect("history");
    assert_eq!(page.messages.len(), 1);
    let message = &page.messages[0];
    assert_eq!(message.id, MessageId::from("msg_1"));
    assert_eq!(message.speaker_kind, SpeakerKind::Companion);
    let cause = message.cause.as_ref().expect("cause");
    assert_eq!(cause.kind, StimulusKind::ScheduleDue);
    assert_eq!(cause.label, "予定：水やり");
    assert_eq!(
        message.witness_companion_ids,
        vec![CompanionId::from("ene")]
    );
    assert_eq!(message.input, None);
    assert_eq!(message.attachments.len(), 1);
    assert!(message.interrupted);

    // An unknown `after` cursor answers 410 with `reason: "cursor_gone"`.
    let error = client
        .history(&HistoryQuery {
            companion_id: None,
            before: None,
            after: Some(MessageId::from("msg_gone")),
            limit: 50,
        })
        .await
        .expect_err("an unknown cursor is a typed 410");
    match error {
        SdkError::Http { status, error } => {
            assert_eq!(status, 410);
            assert_eq!(error.reason, ErrorReason::CursorGone);
            assert_eq!(error.message, "cursor no longer held; retake the snapshot");
        }
        other => panic!("expected SdkError::Http, got {other:?}"),
    }
}

/// The host-side SAS the pairing handler derived, so the test can compare
/// the code each side computes locally.
type PairingSas = Arc<Mutex<Option<String>>>;

/// `POST /v1/pairings`: answers with the server's half of the SAS material
/// and derives the host-side SAS from the same material, locally.
async fn pairing_handler(
    State(host_sas): State<PairingSas>,
    Json(request): Json<CreatePairingRequest>,
) -> Response {
    assert_eq!(request.client_nonce, "client-nonce-1");
    assert_eq!(request.roles, vec![ClientRole::Presence]);
    let response = CreatePairingResponse {
        pairing_id: "pair_1".to_owned(),
        server_nonce: "server-nonce-1".to_owned(),
        secret: "claim-secret".to_owned(),
        expires_at: "2026-01-01T00:10:00Z".to_owned(),
    };
    *host_sas.lock().expect("sas lock") = Some(derive_pairing_sas(
        &response.pairing_id,
        &response.server_nonce,
        &request.client_nonce,
        None,
    ));
    Json(response).into_response()
}

#[tokio::test]
async fn http_pairing_derives_the_same_sas_on_both_sides() {
    let host_sas: PairingSas = Arc::new(Mutex::new(None));
    let router = Router::new()
        .route("/v1/pairings", post(pairing_handler))
        .with_state(host_sas.clone());
    let host = TestHost::spawn(router).await;
    // The pairing endpoint ignores the Bearer token.
    let client = HostHttpClient::new(host.base_url.clone(), None);

    let response = client
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from("desk-01"),
            label: "Test PC".to_owned(),
            roles: vec![ClientRole::Presence],
            client_nonce: "client-nonce-1".to_owned(),
        })
        .await
        .expect("create pairing");
    assert_eq!(response.pairing_id, "pair_1");
    assert_eq!(response.server_nonce, "server-nonce-1");

    // The verification code itself never crosses the wire.
    let wire = serde_json::to_value(&response).expect("json");
    assert!(wire.get("code").is_none());

    // Both sides derive the same 6-digit SAS locally from the nonces.
    let client_sas = derive_pairing_sas(
        &response.pairing_id,
        &response.server_nonce,
        "client-nonce-1",
        None,
    );
    let host_side = host_sas
        .lock()
        .expect("sas lock")
        .clone()
        .expect("the host derived its SAS");
    assert_eq!(client_sas, host_side);
    assert_eq!(client_sas.len(), 6);
    assert!(client_sas.chars().all(|c| c.is_ascii_digit()));
}

/// The host-wide settings the test host holds, so GET and PUT round-trip.
type SettingsStore = Arc<Mutex<HostSettingsView>>;

async fn host_settings_get(State(settings): State<SettingsStore>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    Json(settings.lock().expect("settings lock").clone()).into_response()
}

async fn host_settings_put(
    State(settings): State<SettingsStore>,
    headers: HeaderMap,
    Json(request): Json<PutHostSettingsRequest>,
) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    let mut guard = settings.lock().expect("settings lock");
    if request.revision != guard.revision {
        return error_response(
            StatusCode::CONFLICT,
            ErrorReason::ChangedElsewhere,
            "setting revision mismatch",
        );
    }
    *guard = HostSettingsView {
        timezone: request.timezone.clone(),
        lan_direct_enabled: request.lan_direct_enabled,
        revision: request.revision + 1,
    };
    StatusCode::NO_CONTENT.into_response()
}

async fn backup_handler(headers: HeaderMap, Json(request): Json<BackupRequest>) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    Json(BackupResponse {
        path: request.path.clone(),
        bytes: 4096,
    })
    .into_response()
}

#[tokio::test]
async fn http_host_settings_and_backup_round_trip() {
    let settings: SettingsStore = Arc::new(Mutex::new(HostSettingsView {
        timezone: "Asia/Tokyo".to_owned(),
        lan_direct_enabled: false,
        revision: 1,
    }));
    let router = Router::new()
        .route(
            "/v1/settings/host",
            get(host_settings_get).put(host_settings_put),
        )
        .route("/v1/backup", post(backup_handler))
        .with_state(settings);
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    let view = client.host_settings().await.expect("host settings");
    assert_eq!(view.timezone, "Asia/Tokyo");
    assert!(!view.lan_direct_enabled);
    assert_eq!(view.revision, 1);

    client
        .put_host_settings(&PutHostSettingsRequest {
            timezone: "Europe/Berlin".to_owned(),
            lan_direct_enabled: true,
            revision: view.revision,
        })
        .await
        .expect("put host settings");
    let updated = client
        .host_settings()
        .await
        .expect("host settings after the put");
    assert_eq!(updated.timezone, "Europe/Berlin");
    assert!(updated.lan_direct_enabled);
    assert_eq!(updated.revision, 2);

    // A stale revision is a typed 409.
    let error = client
        .put_host_settings(&PutHostSettingsRequest {
            timezone: "Asia/Tokyo".to_owned(),
            lan_direct_enabled: false,
            revision: 1,
        })
        .await
        .expect_err("a stale revision conflicts");
    assert!(matches!(error, SdkError::Http { status: 409, .. }));

    let backup = client
        .backup(&BackupRequest {
            path: "C:/ene-backup/ene.db".to_owned(),
        })
        .await
        .expect("backup");
    assert_eq!(backup.path, "C:/ene-backup/ene.db");
    assert_eq!(backup.bytes, 4096);
}

/// The `escalate_to_user` flags the answer endpoint received, in order.
type AnswerFlags = Arc<Mutex<Vec<bool>>>;

async fn interaction_answer_handler(
    State(flags): State<AnswerFlags>,
    headers: HeaderMap,
    Path(interaction_id): Path<String>,
    Json(request): Json<InteractionAnswerRequest>,
) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    assert_eq!(interaction_id, "int_1");
    assert_eq!(request.choice_id, "allow_once");
    flags
        .lock()
        .expect("flags lock")
        .push(request.escalate_to_user);
    StatusCode::NO_CONTENT.into_response()
}

#[tokio::test]
async fn http_interaction_answer_and_escalation_flags() {
    let flags: AnswerFlags = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route(
            "/v1/interactions/{id}/answer",
            post(interaction_answer_handler),
        )
        .with_state(flags.clone());
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    client
        .answer_interaction(&InteractionId::from("int_1"), "allow_once")
        .await
        .expect("answer interaction");
    client
        .escalate_interaction(&InteractionId::from("int_1"), "allow_once")
        .await
        .expect("escalate interaction");

    assert_eq!(*flags.lock().expect("flags lock"), vec![false, true]);
}

/// A standard resource route whose capability-providing plugin is turned
/// off: `409` with `reason: "plugin_disabled"`.
async fn plugin_action_disabled_handler(headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ErrorReason::Unauthorized,
            "bad token",
        );
    }
    error_response(
        StatusCode::CONFLICT,
        ErrorReason::PluginDisabled,
        "memory.v1 is turned off",
    )
}

#[tokio::test]
async fn http_plugin_disabled_conflict_decodes_as_typed_error() {
    let router = Router::new().route(
        "/v1/plugins/{id}/action",
        post(plugin_action_disabled_handler),
    );
    let host = TestHost::spawn(router).await;
    let client = HostHttpClient::new(host.base_url.clone(), Some(TOKEN.to_owned()));

    let error = client
        .plugin_action(
            &PluginId::from("memory.v1"),
            &PluginActionRequest {
                action: "remember".to_owned(),
                params: serde_json::json!({}),
            },
        )
        .await
        .expect_err("a disabled plugin answers 409");
    match error {
        SdkError::Http { status, error } => {
            assert_eq!(status, 409);
            assert_eq!(error.reason, ErrorReason::PluginDisabled);
            assert_eq!(error.message, "memory.v1 is turned off");
        }
        other => panic!("expected SdkError::Http, got {other:?}"),
    }
}

// --- Control WS ------------------------------------------------------------

/// The hellos the test host received, so tests can assert on them, and how
/// many sessions it has handed out.
struct ControlState {
    hellos: mpsc::Sender<HelloPayload>,
    sessions: std::sync::atomic::AtomicU32,
}

impl ControlState {
    /// A state that answers each connection with the next session id.
    fn new(hellos: mpsc::Sender<HelloPayload>) -> Self {
        Self {
            hellos,
            sessions: std::sync::atomic::AtomicU32::new(0),
        }
    }

    /// The id this connection is given; every connection gets its own.
    fn next_session(&self) -> String {
        let count = self
            .sessions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        format!("sess_{count}")
    }
}

async fn send_control(socket: &mut WebSocket, message: &ServerControlMessage) {
    let envelope = message.to_envelope(None).expect("envelope");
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

/// The full-featured test session: a fresh welcome, two frames, then `ping`
/// answered with `pong`.
async fn control_session(mut socket: WebSocket, state: Arc<ControlState>) {
    let Some(hello) = read_hello(&mut socket).await else {
        return;
    };
    state.hellos.send(hello.clone()).await.expect("hello");
    send_control(
        &mut socket,
        &ServerControlMessage::Welcome(WelcomePayload {
            session_id: state.next_session(),
            supported_versions: vec![1],
        }),
    )
    .await;
    send_control(
        &mut socket,
        &ServerControlMessage::StateGuard {
            interaction_pending: false,
        },
    )
    .await;
    send_control(
        &mut socket,
        &ServerControlMessage::StateGuard {
            interaction_pending: true,
        },
    )
    .await;
    while let Some(Ok(message)) = socket.recv().await {
        match message {
            Message::Text(text) => {
                let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
                if envelope.kind == "ping" {
                    send_control(&mut socket, &ServerControlMessage::Pong).await;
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
async fn control_hello_welcome_and_ping() {
    let (tx, mut rx) = mpsc::channel(8);
    let router = Router::new()
        .route("/v1/ws/control", get(control_handler))
        .with_state(Arc::new(ControlState::new(tx)));
    let host = TestHost::spawn(router).await;
    let config = control_config(&host.base_url);

    let mut session = ControlSession::connect(&config).await.expect("connect");
    assert_eq!(session.session_id(), "sess_1");
    assert_eq!(session.welcome().supported_versions, vec![1]);

    let hello = rx.recv().await.expect("the host saw the hello");
    assert_eq!(hello.auth.expect("auth").token, TOKEN);
    assert_eq!(hello.client_id, ClientId::from("desk-01"));
    assert_eq!(hello.watch_kinds, vec!["window.focus".to_owned()]);

    let (_, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(
        message,
        ServerControlMessage::StateGuard {
            interaction_pending: false
        }
    );
    let (_, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(
        message,
        ServerControlMessage::StateGuard {
            interaction_pending: true
        }
    );

    // ping -> pong.
    session
        .send(&ClientControlMessage::Ping, None)
        .await
        .expect("send ping");
    let (envelope, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(message, ServerControlMessage::Pong);
    assert_eq!(envelope.kind, "pong");
    session.close().await.expect("close");

    // A reconnect is a plain `connect`, and the host hands out a new session
    // id for it: nothing is resumed by name.
    let again = ControlSession::connect(&config)
        .await
        .expect("a reconnect is a fresh connect");
    assert_eq!(again.session_id(), "sess_2");
    rx.recv().await.expect("the host saw the second hello");
    again.close().await.expect("close");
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
            supported_versions: vec![1],
        }),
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

/// A session that answers every frame carrying an `id` with a `reply`
/// echoing that id: `node.event` gets an accepted reply, `client.update` a
/// refused one.
async fn control_reply_session(mut socket: WebSocket) {
    if read_hello(&mut socket).await.is_none() {
        return;
    }
    send_control(
        &mut socket,
        &ServerControlMessage::Welcome(WelcomePayload {
            session_id: "sess_1".to_owned(),
            supported_versions: vec![1],
        }),
    )
    .await;
    while let Some(Ok(Message::Text(text))) = socket.recv().await {
        let envelope: RawEnvelope = serde_json::from_str(&text).expect("envelope");
        let Some(id) = envelope.id.clone() else {
            continue;
        };
        let message = ClientControlMessage::from_envelope(envelope).expect("control message");
        let reply = match message {
            ClientControlMessage::NodeEvent(_) => ServerControlMessage::Reply(ReplyPayload::ok()),
            ClientControlMessage::ClientUpdate(_) => {
                ServerControlMessage::Reply(ReplyPayload::err(ErrorPayload {
                    reason: ErrorReason::NotFound,
                    message: "no such client".to_owned(),
                    field: None,
                    supported_versions: None,
                }))
            }
            _ => continue,
        };
        let envelope = reply.to_envelope(Some(id)).expect("envelope");
        let text = serde_json::to_string(&envelope).expect("json");
        socket.send(Message::Text(text.into())).await.expect("send");
    }
}

#[tokio::test]
async fn control_reply_frames_correlate_by_id_and_carry_ok_and_error() {
    let router = Router::new().route(
        "/v1/ws/control",
        get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(control_reply_session) }),
    );
    let host = TestHost::spawn(router).await;
    let mut session = ControlSession::connect(&control_config(&host.base_url))
        .await
        .expect("connect");

    // An accepted reply: `ok`, correlated by `id`.
    session
        .send(
            &ClientControlMessage::NodeEvent(StimulusInput {
                urgency: Urgency::DropIfBusy,
                target_companion_id: None,
                text: Some("hello".to_owned()),
                watch_ids: Vec::new(),
                blob_ids: Vec::new(),
                local_only: false,
                app: None,
            }),
            Some("msg_1".to_owned()),
        )
        .await
        .expect("send node.event");
    let (envelope, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(envelope.id.as_deref(), Some("msg_1"));
    let ServerControlMessage::Reply(reply) = message else {
        panic!("expected a reply, got {message:?}");
    };
    assert!(reply.ok);
    assert!(reply.error.is_none());

    // A refused reply: `ok: false` with the typed error payload.
    session
        .send(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: Some("Renamed".to_owned()),
                ..ClientUpdatePayload::default()
            }),
            Some("msg_2".to_owned()),
        )
        .await
        .expect("send client.update");
    let (envelope, message) = session.recv().await.expect("recv").expect("frame");
    assert_eq!(envelope.id.as_deref(), Some("msg_2"));
    let ServerControlMessage::Reply(reply) = message else {
        panic!("expected a reply, got {message:?}");
    };
    assert!(!reply.ok);
    let error = reply.error.expect("error payload");
    assert_eq!(error.reason, ErrorReason::NotFound);
    assert_eq!(error.message, "no such client");

    session.close().await.expect("close");
}

// --- Voice WS --------------------------------------------------------------

struct VoiceState {
    hellos: mpsc::Sender<VoiceHelloPayload>,
}

async fn send_voice(socket: &mut WebSocket, message: &ServerVoiceMessage) {
    let envelope = message.to_envelope(None).expect("envelope");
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
