#![forbid(unsafe_code)]

//! The async HTTP client for the `/v1/*` API, and the error type every SDK
//! transport shares. Bodies and answers are the [`ene_protocol::http`] DTOs; a
//! refusal with the typed `ErrorResponse` body is [`SdkError::Http`], an
//! ill-formed answer is [`SdkError::Transport`] or [`SdkError::Protocol`].

use std::fmt;

use ene_domain::id::{BlobId, ClientId, CompanionId, ConnectionId, PluginId, TurnId, UtteranceId};
use ene_protocol::control::{ConnectionCheckView, ErrorPayload, NodeState};
use ene_protocol::http::{
    BackupRequest, BackupResponse, BlobUploadResponse, ChatSendRequest, ClientSummary,
    CreatePairingRequest, CreatePairingResponse, ErrorResponse, HealthResponse,
    HistoryEraseResponse, HistoryQuery, HistoryResponse, HostSettingsView, PairingListResponse,
    PairingPollResponse, PairingSummary, PluginActionRequest, PluginActionResponse,
    PutCompanionRequest, PutConnectionRequest, PutHostSettingsRequest, PutModelAssignmentsRequest,
    PutPluginRequest, SetNodeEnabledRequest, StimulusRequest, UsageQuery, UsageResponse,
};
use reqwest::{Method, RequestBuilder};
use serde::{Serialize, de::DeserializeOwned};
use url::Url;

pub use ene_protocol::http::derive_pairing_sas;

/// The header `poll_pairing` authenticates with; the claim secret stays out of the URL.
pub const PAIRING_SECRET_HEADER: &str = "x-pairing-secret";

#[derive(Debug)]
pub enum SdkError {
    /// The host answered a non-success status with its typed `ErrorResponse`.
    Http { status: u16, error: ErrorPayload },
    /// The request never reached the host, or the socket broke mid-session.
    Transport(anyhow::Error),
    /// The answer was not valid protocol, including an in-band WS `error` frame.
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
        let Self::Protocol(error) = self else {
            return None;
        };
        error.downcast_ref::<RemoteError>().map(|r| &r.0)
    }
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, error } => {
                let (reason, message) = (&error.reason, &error.message);
                write!(f, "host answered HTTP {status}: {reason:?}: {message}")
            }
            Self::Transport(error) => write!(f, "transport failed: {error}"),
            Self::Protocol(error) => write!(f, "protocol violation: {error}"),
        }
    }
}

impl std::error::Error for SdkError {}

/// An `error` frame the host sent inside a WebSocket session; see [`SdkError::remote_error`].
#[derive(Debug)]
pub struct RemoteError(pub ErrorPayload);

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RemoteError(error) = self;
        write!(f, "host error frame: {:?}: {}", error.reason, error.message)
    }
}

impl std::error::Error for RemoteError {}

#[derive(Debug, serde::Deserialize)]
struct ClientListResponse {
    clients: Vec<ClientSummary>,
}

#[derive(Debug, serde::Deserialize)]
struct NodeListResponse {
    nodes: Vec<NodeState>,
}

#[derive(Debug, Serialize)]
struct HistoryEraseRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    companion_id: Option<&'a CompanionId>,
}

/// A typed client for the host's `/v1/*` HTTP API. `base_url` is normalized to
/// end in `/`; the token goes out as `Authorization: Bearer <token>` when present.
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
        let mut base = base_url;
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        base.set_query(None);
        base.set_fragment(None);
        Self {
            client,
            base,
            token,
        }
    }

    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, SdkError> {
        let url = self
            .base
            .join(path)
            .map_err(|e| SdkError::protocol(format!("bad endpoint path `{path}`: {e}")))?;
        let builder = self.client.request(method, url);
        Ok(match &self.token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        })
    }

    /// Builds a request with a JSON body (the workspace `reqwest` lacks its `json` feature).
    fn request_json(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<RequestBuilder, SdkError> {
        let bytes = serde_json::to_vec(body).map_err(SdkError::protocol)?;
        Ok(self
            .request(method, path)?
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes))
    }

    /// Executes one request: the answer's bytes, or the typed [`SdkError`].
    async fn roundtrip(&self, builder: RequestBuilder) -> Result<Vec<u8>, SdkError> {
        let response = builder.send().await.map_err(SdkError::transport)?;
        if !response.status().is_success() {
            return Err(decode_error(response).await);
        }
        let bytes = response.bytes().await.map_err(SdkError::transport)?;
        Ok(bytes.to_vec())
    }

    async fn decode<T: DeserializeOwned>(&self, builder: RequestBuilder) -> Result<T, SdkError> {
        serde_json::from_slice(&self.roundtrip(builder).await?).map_err(SdkError::protocol)
    }

    async fn send<T: DeserializeOwned>(&self, method: Method, path: &str) -> Result<T, SdkError> {
        self.decode(self.request(method, path)?).await
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, SdkError> {
        self.decode(self.request_json(method, path, body)?).await
    }

    async fn send_empty(&self, method: Method, path: &str) -> Result<(), SdkError> {
        let builder = self.request(method, path)?;
        self.roundtrip(builder).await.map(|_| ())
    }

    async fn send_empty_json(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<(), SdkError> {
        let builder = self.request_json(method, path, body)?;
        self.roundtrip(builder).await.map(|_| ())
    }

    pub async fn health(&self) -> Result<HealthResponse, SdkError> {
        self.send(Method::GET, "v1/health").await
    }

    /// `POST /v1/pairings`: both sides derive the SAS via [`derive_pairing_sas`]; never sent.
    pub async fn create_pairing(
        &self,
        request: &CreatePairingRequest,
    ) -> Result<CreatePairingResponse, SdkError> {
        self.send_json(Method::POST, "v1/pairings", request).await
    }

    pub async fn poll_pairing(
        &self,
        pairing_id: &str,
        claim_secret: &str,
    ) -> Result<PairingPollResponse, SdkError> {
        let mut builder = self.request(Method::GET, &format!("v1/pairings/{pairing_id}"))?;
        builder = builder.header(PAIRING_SECRET_HEADER, claim_secret);
        self.decode(builder).await
    }

    pub async fn list_pairings(&self) -> Result<Vec<PairingSummary>, SdkError> {
        let list: PairingListResponse = self.send(Method::GET, "v1/pairings").await?;
        Ok(list.pairings)
    }

    pub async fn cancel_pairing(&self, pairing_id: &str) -> Result<(), SdkError> {
        let path = format!("v1/pairings/{pairing_id}");
        self.send_empty(Method::DELETE, &path).await
    }

    pub async fn approve_pairing(&self, pairing_id: &str) -> Result<(), SdkError> {
        let path = format!("v1/pairings/{pairing_id}/approve");
        self.send_empty(Method::POST, &path).await
    }

    pub async fn list_clients(&self) -> Result<Vec<ClientSummary>, SdkError> {
        let list: ClientListResponse = self.send(Method::GET, "v1/clients").await?;
        Ok(list.clients)
    }

    pub async fn revoke_client(&self, client_id: &ClientId) -> Result<(), SdkError> {
        let path = format!("v1/clients/{client_id}");
        self.send_empty(Method::DELETE, &path).await
    }

    pub async fn list_nodes(&self) -> Result<Vec<NodeState>, SdkError> {
        let list: NodeListResponse = self.send(Method::GET, "v1/nodes").await?;
        Ok(list.nodes)
    }

    /// `PUT /v1/nodes/{client_id}`: the body carries the `revision` locking expects.
    pub async fn set_node_enabled(
        &self,
        client_id: &ClientId,
        enabled: bool,
        revision: u64,
    ) -> Result<(), SdkError> {
        let body = SetNodeEnabledRequest { enabled, revision };
        let path = format!("v1/nodes/{client_id}");
        self.send_empty_json(Method::PUT, &path, &body).await
    }

    pub async fn upload_blob(
        &self,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<BlobUploadResponse, SdkError> {
        let mut builder = self.request(Method::POST, "v1/blobs")?;
        builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
        self.decode(builder.body(bytes)).await
    }

    pub async fn download_blob(&self, blob_id: &BlobId) -> Result<Vec<u8>, SdkError> {
        let path = format!("v1/blobs/{blob_id}");
        self.roundtrip(self.request(Method::GET, &path)?).await
    }

    pub async fn put_companion(
        &self,
        id: &CompanionId,
        request: &PutCompanionRequest,
    ) -> Result<(), SdkError> {
        let path = format!("v1/companions/{id}");
        self.send_empty_json(Method::PUT, &path, request).await
    }

    /// `DELETE /v1/companions/{id}`: `delete_shared_messages` also erases words shared with others.
    pub async fn delete_companion(
        &self,
        id: &CompanionId,
        delete_shared_messages: bool,
    ) -> Result<(), SdkError> {
        let mut builder = self.request(Method::DELETE, &format!("v1/companions/{id}"))?;
        if delete_shared_messages {
            builder = builder.query(&[("shared_messages", "delete")]);
        }
        self.roundtrip(builder).await.map(|_| ())
    }

    /// `POST /v1/chat/send`: accepted once per `utterance_id`; reply via the Control WS.
    pub async fn send_chat(&self, request: &ChatSendRequest) -> Result<(), SdkError> {
        self.send_empty_json(Method::POST, "v1/chat/send", request)
            .await
    }

    pub async fn send_stimulus(&self, request: &StimulusRequest) -> Result<(), SdkError> {
        self.send_empty_json(Method::POST, "v1/stimuli", request)
            .await
    }

    pub async fn call_companion(&self, id: &CompanionId) -> Result<(), SdkError> {
        let path = format!("v1/companions/{id}/call");
        self.send_empty(Method::POST, &path).await
    }

    pub async fn dismiss_companion(&self, id: &CompanionId) -> Result<(), SdkError> {
        let path = format!("v1/companions/{id}/dismiss");
        self.send_empty(Method::POST, &path).await
    }

    pub async fn stop_utterance(&self, utterance_id: &UtteranceId) -> Result<(), SdkError> {
        let path = format!("v1/utterances/{utterance_id}/stop");
        self.send_empty(Method::POST, &path).await
    }

    pub async fn stop_turn(&self, turn_id: &TurnId) -> Result<(), SdkError> {
        let path = format!("v1/turns/{turn_id}/stop");
        self.send_empty(Method::POST, &path).await
    }

    pub async fn history(&self, query: &HistoryQuery) -> Result<HistoryResponse, SdkError> {
        let builder = self.request(Method::GET, "v1/history")?.query(query);
        self.decode(builder).await
    }

    pub async fn put_connection(
        &self,
        id: &ConnectionId,
        request: &PutConnectionRequest,
    ) -> Result<(), SdkError> {
        let path = format!("v1/connections/{id}");
        self.send_empty_json(Method::PUT, &path, request).await
    }

    pub async fn delete_connection(&self, id: &ConnectionId) -> Result<(), SdkError> {
        let path = format!("v1/connections/{id}");
        self.send_empty(Method::DELETE, &path).await
    }

    pub async fn probe_connection(
        &self,
        id: &ConnectionId,
    ) -> Result<ConnectionCheckView, SdkError> {
        self.send(Method::POST, &format!("v1/connections/{id}/probe"))
            .await
    }

    pub async fn put_model_assignments(
        &self,
        request: &PutModelAssignmentsRequest,
    ) -> Result<(), SdkError> {
        self.send_empty_json(Method::PUT, "v1/models/assignments", request)
            .await
    }

    pub async fn usage(&self, query: &UsageQuery) -> Result<UsageResponse, SdkError> {
        let builder = self.request(Method::GET, "v1/usage")?.query(query);
        self.decode(builder).await
    }

    pub async fn host_settings(&self) -> Result<HostSettingsView, SdkError> {
        self.send(Method::GET, "v1/settings/host").await
    }

    /// `PUT /v1/settings/host`: a stale `revision` is answered `409`.
    pub async fn put_host_settings(
        &self,
        request: &PutHostSettingsRequest,
    ) -> Result<(), SdkError> {
        self.send_empty_json(Method::PUT, "v1/settings/host", request)
            .await
    }

    /// `POST /v1/backup`: online snapshot of the state DB (local authorization only).
    pub async fn backup(&self, request: &BackupRequest) -> Result<BackupResponse, SdkError> {
        self.send_json(Method::POST, "v1/backup", request).await
    }

    pub async fn put_plugin(
        &self,
        id: &PluginId,
        request: &PutPluginRequest,
    ) -> Result<(), SdkError> {
        let path = format!("v1/plugins/{id}");
        self.send_empty_json(Method::PUT, &path, request).await
    }

    pub async fn plugin_action(
        &self,
        id: &PluginId,
        request: &PluginActionRequest,
    ) -> Result<PluginActionResponse, SdkError> {
        let path = format!("v1/plugins/{id}/action");
        self.send_json(Method::POST, &path, request).await
    }

    /// `DELETE /v1/plugins/{id}/data`: physically erase saved data, optionally one companion's.
    pub async fn erase_plugin_data(
        &self,
        id: &PluginId,
        companion_id: Option<&CompanionId>,
    ) -> Result<(), SdkError> {
        let mut builder = self.request(Method::DELETE, &format!("v1/plugins/{id}/data"))?;
        if let Some(companion_id) = companion_id {
            builder = builder.query(&[("companion_id", companion_id.as_str())]);
        }
        self.roundtrip(builder).await.map(|_| ())
    }

    /// `POST /v1/history/erase`: physically erase history — one companion's, or all.
    pub async fn erase_history(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Result<HistoryEraseResponse, SdkError> {
        let body = HistoryEraseRequest { companion_id };
        self.send_json(Method::POST, "v1/history/erase", &body)
            .await
    }
}

/// Reads a refusal into [`SdkError::Http`], else [`SdkError::Protocol`] if untyped.
async fn decode_error(response: reqwest::Response) -> SdkError {
    let status = response.status().as_u16();
    let bytes = response.bytes().await.ok();
    let parsed: Option<ErrorResponse> = bytes.and_then(|b| serde_json::from_slice(&b).ok());
    match parsed.map(|body| body.error) {
        Some(error) => SdkError::Http { status, error },
        None => SdkError::protocol(format!("HTTP {status}: not an ErrorResponse body")),
    }
}
