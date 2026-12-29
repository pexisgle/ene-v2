#![forbid(unsafe_code)]

//! The async HTTP client for the `/v1/*` API, and the error type
//! every SDK transport shares.
//!
//! [`HostHttpClient`] wraps a `reqwest` client, a normalized base [`Url`] and
//! an optional Bearer token, and exposes one typed method per core endpoint of
//! `docs/api.md` section 5. Bodies and answers are the [`ene_protocol::http`]
//! DTOs, so the SDK never redefines a wire type.
//!
//! Every refusal the host answers with its typed `ErrorResponse` body comes
//! back as [`SdkError::Http`]; a request that never got a well-formed answer
//! is [`SdkError::Transport`] or [`SdkError::Protocol`].

use std::fmt;

use ene_domain::id::{
    BlobId, ClientId, CompanionId, ConnectionId, InteractionId, PluginId, TurnId, UtteranceId,
    WorkSessionId,
};
use ene_protocol::control::{ConnectionCheckView, ErrorPayload, NodeState, WorkSessionSummary};
use ene_protocol::http::{
    BackupRequest, BackupResponse, BlobUploadResponse, ChatSendRequest, ClientSummary,
    CreatePairingRequest, CreatePairingResponse, ErrorResponse, HealthResponse,
    HistoryEraseResponse, HistoryQuery, HistoryResponse, HostSettingsView,
    InteractionAnswerRequest, PairingListResponse, PairingPollResponse, PairingSummary,
    PluginActionRequest, PluginActionResponse, PutCompanionRequest, PutConnectionRequest,
    PutHostSettingsRequest, PutModelAssignmentsRequest, PutPluginRequest, SetNodeEnabledRequest,
    StimulusRequest, UsageQuery, UsageResponse,
};
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

pub use ene_protocol::http::derive_pairing_sas;

/// The header `poll_pairing` authenticates with: the claim secret the
/// pairing application handed out, kept out of the URL so it is not logged.
pub const PAIRING_SECRET_HEADER: &str = "x-pairing-secret";

/// Why one SDK call failed.
#[derive(Debug)]
pub enum SdkError {
    /// The host answered a non-success status with its typed `ErrorResponse`.
    Http { status: u16, error: ErrorPayload },
    /// The request never reached the host, or the socket broke mid-session.
    Transport(anyhow::Error),
    /// The host answered, but the bytes were not valid protocol — including
    /// an in-band WS `error` frame (see [`RemoteError`]).
    Protocol(anyhow::Error),
}

impl SdkError {
    pub(crate) fn transport(error: impl Into<anyhow::Error>) -> Self {
        Self::Transport(error.into())
    }

    pub(crate) fn protocol(
        message: impl fmt::Display + fmt::Debug + Send + Sync + 'static,
    ) -> Self {
        Self::Protocol(anyhow::Error::msg(message))
    }

    /// The typed payload of an in-band WS `error` frame, when this is one.
    pub fn remote_error(&self) -> Option<&ErrorPayload> {
        match self {
            Self::Protocol(error) => error.downcast_ref::<RemoteError>().map(|r| &r.0),
            _ => None,
        }
    }
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, error } => {
                write!(
                    f,
                    "host answered HTTP {status}: {:?}: {}",
                    error.reason, error.message
                )
            }
            Self::Transport(error) => write!(f, "transport failed: {error}"),
            Self::Protocol(error) => write!(f, "protocol violation: {error}"),
        }
    }
}

impl std::error::Error for SdkError {}

/// An `error` frame the host sent inside a WebSocket session.
///
/// WebSocket rejections carry no HTTP status, so they surface as
/// [`SdkError::Protocol`] wrapping this type; reach the typed payload through
/// [`SdkError::remote_error`] or `anyhow::Error::downcast_ref`.
#[derive(Debug)]
pub struct RemoteError(pub ErrorPayload);

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "host error frame: {:?}: {}",
            self.0.reason, self.0.message
        )
    }
}

impl std::error::Error for RemoteError {}

/// The response wrapper `GET /v1/clients` answers with.
#[derive(Debug, Serialize, serde::Deserialize)]
struct ClientListResponse {
    clients: Vec<ClientSummary>,
}

/// The response wrapper `GET /v1/nodes` answers with.
#[derive(Debug, Serialize, serde::Deserialize)]
struct NodeListResponse {
    nodes: Vec<NodeState>,
}

/// The response wrapper `GET /v1/work/sessions` answers with.
#[derive(Debug, Serialize, serde::Deserialize)]
struct WorkSessionListResponse {
    work_sessions: Vec<WorkSessionSummary>,
}

/// The body `POST /v1/history/erase` takes: erase one companion's history,
/// or every companion's when `companion_id` is absent.
#[derive(Debug, Serialize)]
struct HistoryEraseRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    companion_id: Option<&'a CompanionId>,
}

/// A typed client for the host's `/v1/*` HTTP API.
///
/// `base_url` is normalized to end in `/` so endpoint paths join onto it;
/// the token, when present, goes out as `Authorization: Bearer <token>` on
/// every request (the pairing and `health` endpoints ignore it).
#[derive(Debug, Clone)]
pub struct HostHttpClient {
    client: reqwest::Client,
    base: Url,
    token: Option<String>,
}

impl HostHttpClient {
    /// A client with a default `reqwest` transport.
    pub fn new(base_url: Url, token: Option<String>) -> Self {
        Self::with_client(reqwest::Client::new(), base_url, token)
    }

    /// A client on a caller-supplied `reqwest` transport (timeouts, proxies).
    pub fn with_client(client: reqwest::Client, base_url: Url, token: Option<String>) -> Self {
        Self {
            client,
            base: normalize_base(base_url),
            token,
        }
    }

    fn url(&self, path: &str) -> Result<Url, SdkError> {
        self.base
            .join(path)
            .map_err(|error| SdkError::protocol(format!("bad endpoint path `{path}`: {error}")))
    }

    fn request(&self, method: Method, path: &str) -> Result<reqwest::RequestBuilder, SdkError> {
        Ok(self.request_at(method, self.url(path)?))
    }

    /// Applies the Bearer token to a request built for one `url`.
    fn request_at(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        let builder = self.client.request(method, url);
        match &self.token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }

    /// Builds a request with a JSON body. The workspace `reqwest` builds
    /// without its `json` feature, so the body is serialized here.
    fn request_json(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<reqwest::RequestBuilder, SdkError> {
        let bytes = serde_json::to_vec(body).map_err(SdkError::protocol)?;
        Ok(self
            .request(method, path)?
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes))
    }

    /// Executes one request, mapping the answer to a success `Response` or
    /// the typed [`SdkError`].
    async fn execute(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, SdkError> {
        let response = builder.send().await.map_err(SdkError::transport)?;
        if response.status().is_success() {
            return Ok(response);
        }
        Err(decode_error(response).await)
    }

    async fn send<T: DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<T, SdkError> {
        let bytes = self
            .execute(builder)
            .await?
            .bytes()
            .await
            .map_err(SdkError::transport)?;
        serde_json::from_slice::<T>(&bytes).map_err(SdkError::protocol)
    }

    async fn send_empty(&self, builder: reqwest::RequestBuilder) -> Result<(), SdkError> {
        self.execute(builder).await?;
        Ok(())
    }

    async fn send_bytes(&self, builder: reqwest::RequestBuilder) -> Result<Vec<u8>, SdkError> {
        Ok(self
            .execute(builder)
            .await?
            .bytes()
            .await
            .map_err(SdkError::transport)?
            .to_vec())
    }

    /// `GET /v1/health`: the host is up and which protocol versions it speaks.
    pub async fn health(&self) -> Result<HealthResponse, SdkError> {
        self.send(self.request(Method::GET, "v1/health")?).await
    }

    /// `POST /v1/pairings`: apply for a token bound to a `client_id`.
    ///
    /// The request carries the device's `client_nonce`; the answer carries
    /// the host's `server_nonce` and never the verification code itself.
    /// Both sides derive the 6-digit SAS locally with
    /// [`derive_pairing_sas`] and the person confirms the codes match.
    pub async fn create_pairing(
        &self,
        request: &CreatePairingRequest,
    ) -> Result<CreatePairingResponse, SdkError> {
        self.send(self.request_json(Method::POST, "v1/pairings", request)?)
            .await
    }

    /// `GET /v1/pairings/{id}`: poll an application, authenticating with the
    /// claim secret in the [`PAIRING_SECRET_HEADER`] header.
    pub async fn poll_pairing(
        &self,
        pairing_id: &str,
        claim_secret: &str,
    ) -> Result<PairingPollResponse, SdkError> {
        let path = format!("v1/pairings/{pairing_id}");
        let builder = self
            .request(Method::GET, &path)?
            .header(PAIRING_SECRET_HEADER, claim_secret);
        self.send(builder).await
    }

    /// `GET /v1/pairings`: list active pairing applications with their SAS codes.
    pub async fn list_pairings(&self) -> Result<Vec<PairingSummary>, SdkError> {
        Ok(self
            .send::<PairingListResponse>(self.request(Method::GET, "v1/pairings")?)
            .await?
            .pairings)
    }

    /// `DELETE /v1/pairings/{id}`: cancel a waiting pairing application.
    pub async fn cancel_pairing(&self, pairing_id: &str) -> Result<(), SdkError> {
        let path = format!("v1/pairings/{pairing_id}");
        self.send_empty(self.request(Method::DELETE, &path)?).await
    }

    /// `POST /v1/pairings/{id}/approve`: approve a pairing application.
    pub async fn approve_pairing(&self, pairing_id: &str) -> Result<(), SdkError> {
        let path = format!("v1/pairings/{pairing_id}/approve");
        self.send_empty(self.request(Method::POST, &path)?).await
    }

    /// `GET /v1/clients`: every paired device.
    pub async fn list_clients(&self) -> Result<Vec<ClientSummary>, SdkError> {
        Ok(self
            .send::<ClientListResponse>(self.request(Method::GET, "v1/clients")?)
            .await?
            .clients)
    }

    /// `DELETE /v1/clients/{client_id}`: revoke a device's token.
    pub async fn revoke_client(&self, client_id: &ClientId) -> Result<(), SdkError> {
        let path = format!("v1/clients/{client_id}");
        self.send_empty(self.request(Method::DELETE, &path)?).await
    }

    /// `GET /v1/nodes`: every paired node and whether it may take calls.
    pub async fn list_nodes(&self) -> Result<Vec<NodeState>, SdkError> {
        Ok(self
            .send::<NodeListResponse>(self.request(Method::GET, "v1/nodes")?)
            .await?
            .nodes)
    }

    /// `PUT /v1/nodes/{client_id}`: pause or resume a node's tool publication.
    ///
    /// The wire body carries a `revision` for optimistic locking
    /// (`docs/api.md` section 5), so the caller passes the revision it last
    /// saw in [`NodeState::revision`].
    pub async fn set_node_enabled(
        &self,
        client_id: &ClientId,
        enabled: bool,
        revision: u64,
    ) -> Result<(), SdkError> {
        let path = format!("v1/nodes/{client_id}");
        let body = SetNodeEnabledRequest { enabled, revision };
        self.send_empty(self.request_json(Method::PUT, &path, &body)?)
            .await
    }

    /// `POST /v1/blobs`: upload a short-lived binary, answered with its id.
    pub async fn upload_blob(
        &self,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<BlobUploadResponse, SdkError> {
        let builder = self
            .request(Method::POST, "v1/blobs")?
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(bytes);
        self.send(builder).await
    }

    /// `GET /v1/blobs/{blob_id}`: download a blob's bytes.
    pub async fn download_blob(&self, blob_id: &BlobId) -> Result<Vec<u8>, SdkError> {
        let path = format!("v1/blobs/{blob_id}");
        self.send_bytes(self.request(Method::GET, &path)?).await
    }

    /// `PUT /v1/companions/{id}`: create or replace a companion.
    pub async fn put_companion(
        &self,
        id: &CompanionId,
        request: &PutCompanionRequest,
    ) -> Result<(), SdkError> {
        let path = format!("v1/companions/{id}");
        self.send_empty(self.request_json(Method::PUT, &path, request)?)
            .await
    }

    /// `DELETE /v1/companions/{id}`: delete a companion; `delete_shared_messages`
    /// also erases its words from the companions that shared the conversation.
    pub async fn delete_companion(
        &self,
        id: &CompanionId,
        delete_shared_messages: bool,
    ) -> Result<(), SdkError> {
        let mut url = self.url(&format!("v1/companions/{id}"))?;
        if delete_shared_messages {
            url.query_pairs_mut()
                .append_pair("shared_messages", "delete");
        }
        self.send_empty(self.request_at(Method::DELETE, url)).await
    }

    /// `POST /v1/chat/send`: send a typed sentence. The host accepts it as the
    /// `utterance_id` the caller made, so a resend is accepted once; the answer
    /// is `202` with no body and the reply arrives over the Control WS.
    pub async fn send_chat(&self, request: &ChatSendRequest) -> Result<(), SdkError> {
        self.send_empty(self.request_json(Method::POST, "v1/chat/send", request)?)
            .await
    }

    /// `POST /v1/stimuli`: send a touch or an observation.
    pub async fn send_stimulus(&self, request: &StimulusRequest) -> Result<(), SdkError> {
        self.send_empty(self.request_json(Method::POST, "v1/stimuli", request)?)
            .await
    }

    /// `POST /v1/companions/{id}/call`: call a companion onto this device.
    pub async fn call_companion(&self, id: &CompanionId) -> Result<(), SdkError> {
        let path = format!("v1/companions/{id}/call");
        self.send_empty(self.request(Method::POST, &path)?).await
    }

    /// `POST /v1/companions/{id}/dismiss`: put a companion on this device to
    /// rest until it is called again.
    pub async fn dismiss_companion(&self, id: &CompanionId) -> Result<(), SdkError> {
        let path = format!("v1/companions/{id}/dismiss");
        self.send_empty(self.request(Method::POST, &path)?).await
    }

    /// `POST /v1/utterances/{id}/stop`: stop every turn that grew from one
    /// utterance.
    pub async fn stop_utterance(&self, utterance_id: &UtteranceId) -> Result<(), SdkError> {
        let path = format!("v1/utterances/{utterance_id}/stop");
        self.send_empty(self.request(Method::POST, &path)?).await
    }

    /// `POST /v1/turns/{id}/stop`: stop one turn.
    pub async fn stop_turn(&self, turn_id: &TurnId) -> Result<(), SdkError> {
        let path = format!("v1/turns/{turn_id}/stop");
        self.send_empty(self.request(Method::POST, &path)?).await
    }

    /// `GET /v1/history`: one page of a companion's timeline or of the
    /// user-view master log.
    pub async fn history(&self, query: &HistoryQuery) -> Result<HistoryResponse, SdkError> {
        self.send(self.request(Method::GET, "v1/history")?.query(query))
            .await
    }

    /// `POST /v1/interactions/{id}/answer`: answer a confirmation card
    /// (`escalate_to_user: false`).
    pub async fn answer_interaction(
        &self,
        interaction_id: &InteractionId,
        choice_id: &str,
    ) -> Result<(), SdkError> {
        self.answer(interaction_id, choice_id, false).await
    }

    /// `POST /v1/interactions/{id}/answer`: escalate a confirmation card to
    /// the person instead of resolving it (`escalate_to_user: true`), so the
    /// `interaction.open` frame goes out to a presence UI.
    pub async fn escalate_interaction(
        &self,
        interaction_id: &InteractionId,
        choice_id: &str,
    ) -> Result<(), SdkError> {
        self.answer(interaction_id, choice_id, true).await
    }

    async fn answer(
        &self,
        interaction_id: &InteractionId,
        choice_id: &str,
        escalate_to_user: bool,
    ) -> Result<(), SdkError> {
        let path = format!("v1/interactions/{interaction_id}/answer");
        let body = InteractionAnswerRequest {
            choice_id: choice_id.to_owned(),
            escalate_to_user,
        };
        self.send_empty(self.request_json(Method::POST, &path, &body)?)
            .await
    }

    /// `GET /v1/work/sessions`: the running work sessions.
    pub async fn list_work_sessions(&self) -> Result<Vec<WorkSessionSummary>, SdkError> {
        Ok(self
            .send::<WorkSessionListResponse>(self.request(Method::GET, "v1/work/sessions")?)
            .await?
            .work_sessions)
    }

    /// `POST /v1/work/sessions/{id}/stop`: interrupt one work session.
    pub async fn stop_work_session(&self, session_id: &WorkSessionId) -> Result<(), SdkError> {
        let path = format!("v1/work/sessions/{session_id}/stop");
        self.send_empty(self.request(Method::POST, &path)?).await
    }

    /// `PUT /v1/connections/{id}`: save a provider connection and its key.
    pub async fn put_connection(
        &self,
        id: &ConnectionId,
        request: &PutConnectionRequest,
    ) -> Result<(), SdkError> {
        let path = format!("v1/connections/{id}");
        self.send_empty(self.request_json(Method::PUT, &path, request)?)
            .await
    }

    /// `DELETE /v1/connections/{id}`: delete a provider connection.
    pub async fn delete_connection(&self, id: &ConnectionId) -> Result<(), SdkError> {
        let path = format!("v1/connections/{id}");
        self.send_empty(self.request(Method::DELETE, &path)?).await
    }

    /// `POST /v1/connections/{id}/probe`: check a connection's reachability.
    pub async fn probe_connection(
        &self,
        id: &ConnectionId,
    ) -> Result<ConnectionCheckView, SdkError> {
        let path = format!("v1/connections/{id}/probe");
        self.send(self.request(Method::POST, &path)?).await
    }

    /// `PUT /v1/models/assignments`: replace the whole set of model assignments.
    pub async fn put_model_assignments(
        &self,
        request: &PutModelAssignmentsRequest,
    ) -> Result<(), SdkError> {
        self.send_empty(self.request_json(Method::PUT, "v1/models/assignments", request)?)
            .await
    }

    /// `GET /v1/usage`: the summed usage rows for a day range.
    pub async fn usage(&self, query: &UsageQuery) -> Result<UsageResponse, SdkError> {
        self.send(self.request(Method::GET, "v1/usage")?.query(query))
            .await
    }

    /// `GET /v1/settings/host`: the host-wide settings, with the `revision`
    /// optimistic locking expects on save.
    pub async fn host_settings(&self) -> Result<HostSettingsView, SdkError> {
        self.send(self.request(Method::GET, "v1/settings/host")?)
            .await
    }

    /// `PUT /v1/settings/host`: save the host-wide settings. The `revision`
    /// must match the current one or the host answers `409`.
    pub async fn put_host_settings(
        &self,
        request: &PutHostSettingsRequest,
    ) -> Result<(), SdkError> {
        self.send_empty(self.request_json(Method::PUT, "v1/settings/host", request)?)
            .await
    }

    /// `POST /v1/backup`: write an online snapshot of the state DB to
    /// `request.path` (local authorization only).
    pub async fn backup(&self, request: &BackupRequest) -> Result<BackupResponse, SdkError> {
        self.send(self.request_json(Method::POST, "v1/backup", request)?)
            .await
    }

    /// `PUT /v1/plugins/{id}`: enable or disable a host plugin and save its
    /// declarative settings.
    pub async fn put_plugin(
        &self,
        id: &PluginId,
        request: &PutPluginRequest,
    ) -> Result<(), SdkError> {
        let path = format!("v1/plugins/{id}");
        self.send_empty(self.request_json(Method::PUT, &path, request)?)
            .await
    }

    /// `POST /v1/plugins/{id}/action`: the generic JSON pass-through to a
    /// plugin-published action.
    pub async fn plugin_action(
        &self,
        id: &PluginId,
        request: &PluginActionRequest,
    ) -> Result<PluginActionResponse, SdkError> {
        let path = format!("v1/plugins/{id}/action");
        self.send(self.request_json(Method::POST, &path, request)?)
            .await
    }

    /// `DELETE /v1/plugins/{id}/data`: physically erase a plugin's saved data,
    /// optionally only the part derived from one companion.
    pub async fn erase_plugin_data(
        &self,
        id: &PluginId,
        companion_id: Option<&CompanionId>,
    ) -> Result<(), SdkError> {
        let mut url = self.url(&format!("v1/plugins/{id}/data"))?;
        if let Some(companion_id) = companion_id {
            url.query_pairs_mut()
                .append_pair("companion_id", companion_id.as_str());
        }
        self.send_empty(self.request_at(Method::DELETE, url)).await
    }

    /// `POST /v1/history/erase`: physically erase conversation history — one
    /// companion's, or every companion's when `companion_id` is `None`.
    pub async fn erase_history(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Result<HistoryEraseResponse, SdkError> {
        let body = HistoryEraseRequest { companion_id };
        self.send(self.request_json(Method::POST, "v1/history/erase", &body)?)
            .await
    }
}

/// Makes `base` join-friendly: path ends in `/`, no query or fragment.
fn normalize_base(mut base: Url) -> Url {
    if !base.path().ends_with('/') {
        let path = format!("{}/", base.path());
        base.set_path(&path);
    }
    base.set_query(None);
    base.set_fragment(None);
    base
}

/// Reads a refused response into the typed [`SdkError::Http`], falling back to
/// [`SdkError::Protocol`] when the body is not an `ErrorResponse`.
async fn decode_error(response: reqwest::Response) -> SdkError {
    let status = response.status();
    let body = response.bytes().await;
    let payload = body
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ErrorResponse>(&bytes).ok())
        .map(|body| body.error);
    match payload {
        Some(error) => SdkError::Http {
            status: status.as_u16(),
            error,
        },
        None => SdkError::protocol(format!(
            "HTTP {} answered with a body that is not an ErrorResponse",
            status.as_u16()
        )),
    }
}
