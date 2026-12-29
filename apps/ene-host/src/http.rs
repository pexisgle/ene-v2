#![forbid(unsafe_code)]

//! The `/v1/*` HTTP surface: one thin Axum router over the kernel, the token
//! store and the blob stores, per `docs/api.md` section 5.
//!
//! Every route is either public (`/v1/health`, the two pairing reads), open to
//! both roles (the short-lived blobs) or `presence` only. The middlewares keep
//! those three tables in one place: [`guard`] enforces the `Host` / `Origin` and
//! strict CORS rules before anything else runs, and [`require_presence`] /
//! [`require_any_role`] translate a missing or insufficient token into the
//! typed `ErrorResponse` the clients already parse.

pub mod chat;
pub mod media;
pub mod pairings;
pub mod resources;
pub mod settings;

use crate::auth::{AuthPrincipal, PAIRING_SECRET_HEADER};
use crate::error::{ApiError, ApiResult};
use crate::state::HostState;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use ene_protocol::control::NodeState;
use ene_protocol::envelope::SUPPORTED_VERSIONS;
use ene_protocol::http::HealthResponse;
use std::sync::Arc;

/// The answer `GET /v1/clients` wraps its list in.
#[derive(Debug, serde::Serialize)]
pub struct ClientListResponse {
    /// Every paired device, in id order.
    pub clients: Vec<ene_protocol::http::ClientSummary>,
}

/// The answer `GET /v1/nodes` wraps its list in.
#[derive(Debug, serde::Serialize)]
pub struct NodeListResponse {
    /// Every paired node, in id order.
    pub nodes: Vec<NodeState>,
}

/// The answer `GET /v1/work/sessions` wraps its list in.
#[derive(Debug, serde::Serialize)]
pub struct WorkSessionListResponse {
    /// The work sessions this host knows, oldest first.
    pub work_sessions: Vec<ene_protocol::control::WorkSessionSummary>,
}

/// The answer `GET /v1/providers/{connection_id}/models` wraps its list in.
#[derive(Debug, serde::Serialize)]
pub struct ProviderModelsResponse {
    /// The models the connection offers, as its provider declared them.
    pub models: Vec<ene_plugin_abi::model::ProviderModelInfo>,
}

/// The answer `PUT /v1/avatars` gives: the id the bytes are known by.
#[derive(Debug, serde::Serialize)]
pub struct AvatarResponse {
    /// The SHA-256 of the stored avatar, as lowercase hex.
    pub sha256: String,
}

/// The answer `GET /v1/plugins` wraps its list in.
#[derive(Debug, serde::Serialize)]
pub struct PluginListResponse {
    /// Every plugin the person may configure, in id order.
    pub plugins: Vec<ene_protocol::control::PluginSettingsView>,
}

/// The query `POST /v1/history/erase` takes.
#[derive(Debug, Default, serde::Deserialize)]
pub struct HistoryEraseRequest {
    /// One companion's history, or every companion's when absent.
    #[serde(default)]
    pub companion_id: Option<ene_domain::id::CompanionId>,
}

/// The `?shared_messages=delete` switch of `DELETE /v1/companions/{id}`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SharedMessagesQuery {
    /// `delete` also erases the companion's words from its co-witnesses.
    #[serde(default)]
    pub shared_messages: Option<String>,
}

impl SharedMessagesQuery {
    /// Whether the companion's shared words go with it.
    pub fn deletes_shared(&self) -> bool {
        self.shared_messages.as_deref() == Some("delete")
    }
}

/// The `?companion_id=` switch of `DELETE /v1/plugins/{id}/data`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct CompanionQuery {
    /// Erase only the data derived from this companion.
    #[serde(default)]
    pub companion_id: Option<ene_domain::id::CompanionId>,
}

/// The whole `/v1/*` app.
pub fn router(state: Arc<HostState>) -> Router {
    let open = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/pairings", post(pairings::create_pairing))
        .route(
            "/v1/pairings/{pairing_id}",
            get(pairings::poll_pairing).delete(pairings::cancel_pairing),
        )
        // The two sockets authenticate themselves: their upgrade header or
        // their `hello` carries the token, so they are not behind a role
        // middleware.
        .route("/v1/ws/control", get(crate::ws::control))
        .route("/v1/ws/voice", get(crate::ws::voice));

    let both_roles = Router::new()
        .route(
            "/v1/blobs",
            // Axum buffers a `Bytes` body up to 2 MiB by default, so the
            // route states the store's own bound; `BlobStore::put` still
            // refuses anything above it.
            post(media::upload_blob).layer(DefaultBodyLimit::max(crate::blobs::MAX_BLOB_BYTES)),
        )
        .route("/v1/blobs/{blob_id}", get(media::download_blob))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_any_role,
        ));

    let presence = presence_routes().route_layer(middleware::from_fn_with_state(
        state.clone(),
        require_presence,
    ));

    Router::new()
        .merge(open)
        .merge(both_roles)
        .merge(presence)
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Every route only a paired `presence` device may reach.
fn presence_routes() -> Router<Arc<HostState>> {
    Router::new()
        .route("/v1/pairings", get(pairings::list_pairings))
        .route(
            "/v1/pairings/{pairing_id}/approve",
            post(pairings::approve_pairing),
        )
        .route("/v1/clients", get(pairings::list_clients))
        .route("/v1/clients/{client_id}", delete(pairings::revoke_client))
        .route("/v1/nodes", get(pairings::list_nodes))
        .route("/v1/nodes/{client_id}", put(pairings::set_node_enabled))
        .route("/v1/companions/{companion_id}", put(media::put_companion))
        .route(
            "/v1/companions/{companion_id}",
            delete(media::delete_companion),
        )
        .route(
            "/v1/companions/{companion_id}/call",
            post(media::call_companion),
        )
        .route(
            "/v1/companions/{companion_id}/dismiss",
            post(media::dismiss_companion),
        )
        .route(
            "/v1/avatars",
            // A VRM model is much larger than a JSON body, so the route states
            // the avatar store's own bound instead of Axum's 2 MiB default.
            put(media::put_avatar).layer(DefaultBodyLimit::max(crate::blobs::MAX_AVATAR_BYTES)),
        )
        .route("/v1/avatars/{sha256}", get(media::get_avatar))
        .route("/v1/chat/send", post(chat::send_chat))
        .route("/v1/stimuli", post(chat::send_stimulus))
        .route(
            "/v1/utterances/{utterance_id}/stop",
            post(chat::stop_utterance),
        )
        .route("/v1/turns/{turn_id}/stop", post(chat::stop_turn))
        .route("/v1/history", get(chat::history))
        .route("/v1/history/erase", post(settings::erase_history))
        .route(
            "/v1/interactions/{interaction_id}/answer",
            post(chat::answer_interaction),
        )
        .route("/v1/work/sessions", get(chat::list_work_sessions))
        .route(
            "/v1/work/sessions/{session_id}/stop",
            post(chat::stop_work_session),
        )
        .route(
            "/v1/connections/{connection_id}",
            put(settings::put_connection),
        )
        .route(
            "/v1/connections/{connection_id}",
            delete(settings::delete_connection),
        )
        .route(
            "/v1/connections/{connection_id}/probe",
            post(settings::probe_connection),
        )
        .route(
            "/v1/models/assignments",
            put(settings::put_model_assignments),
        )
        .route("/v1/usage", get(settings::usage))
        .route(
            "/v1/providers/{connection_id}/models",
            get(settings::provider_models),
        )
        .route("/v1/plugins", get(settings::list_plugins))
        .route("/v1/plugins/{plugin_id}", put(settings::put_plugin))
        .route(
            "/v1/plugins/{plugin_id}/action",
            post(settings::plugin_action),
        )
        .route(
            "/v1/plugins/{plugin_id}/data",
            delete(settings::erase_plugin_data),
        )
        .route(
            "/v1/settings/host",
            get(settings::get_host_settings).put(settings::put_host_settings),
        )
        // The online snapshot and the approval-plugin switch act with this
        // device's own authority, which the handlers themselves check: a paired
        // phone is still a `presence`, so a role never decides it.
        .route("/v1/backup", post(settings::backup))
        // The typed standard resource routes: thin faces over whichever enabled
        // plugin declares the action set behind them (`docs/design/plugins.md`
        // 3-6).
        .route("/v1/memories", get(resources::list_memories))
        .route(
            "/v1/memories/{id}",
            put(resources::put_memory).delete(resources::delete_memory),
        )
        .route(
            "/v1/mind/{companion_id}",
            get(resources::get_mind).put(resources::put_mind),
        )
        .route("/v1/skills", get(resources::list_skills))
        .route(
            "/v1/skills/{name}",
            get(resources::get_skill)
                .put(resources::put_skill)
                .delete(resources::delete_skill),
        )
        .route("/v1/schedules", get(resources::list_schedules))
        .route(
            "/v1/schedules/{id}",
            put(resources::put_schedule).delete(resources::delete_schedule),
        )
        .route("/v1/audit", get(resources::list_audit))
}

/// `GET /v1/health`: the host is up and which protocol versions it speaks.
async fn health() -> impl IntoResponse {
    Json(HealthResponse {
        status: "ok".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        supported_versions: SUPPORTED_VERSIONS.to_vec(),
    })
}

/// The answer for a path this host does not serve: `GET /` is reserved for the
/// web client and is a `404` until it exists.
async fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// Enforces the `Host` and `Origin` rules and answers `OPTIONS` preflights with
/// strict CORS headers. Nothing else runs before this.
///
/// The `Host` check runs before the `OPTIONS` shortcut, so a preflight is
/// judged exactly as the call it stands in for. A request that carries more
/// than one `Origin`, or one that is not UTF-8, is refused.
async fn guard(State(state): State<Arc<HostState>>, request: Request, next: Next) -> Response {
    let guard = &state.guard;
    let path = request.uri().path().to_owned();
    let origin = match origin_of(request.headers()) {
        Ok(origin) => origin,
        Err(message) => return ApiError::forbidden(message).into_response(),
    };
    let Some(authority) = authority_of(&request) else {
        return ApiError::forbidden("the request named no host").into_response();
    };
    if !guard.accepts_host(&authority) {
        return ApiError::forbidden(format!("{authority} is not this host")).into_response();
    }
    if request.method() == Method::OPTIONS {
        return match guard.cors_origin(origin.as_deref()) {
            Some(origin) => preflight(origin),
            None => ApiError::forbidden("that origin may not call this host").into_response(),
        };
    }
    if let Some(origin) = &origin
        && !guard.accepts_origin(origin)
    {
        return ApiError::forbidden(format!("{origin} may not call this host")).into_response();
    }
    let mut response = next.run(request).await;
    if !response.status().is_success() {
        tracing::debug!(status = response.status().as_u16(), %path, "a request was refused");
    }
    if let Some(origin) = guard.cors_origin(origin.as_deref())
        && let Ok(value) = HeaderValue::from_str(origin)
    {
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        headers.insert(header::VARY, HeaderValue::from_static("origin"));
    }
    response
}

/// The one `Origin` a request names, or `None` when it names none.
///
/// Two `Origin` headers, or one that is not UTF-8, is an error rather than a
/// `None`: a browser never sends either, and collapsing them would let a caller
/// choose which of its origins it is judged by.
fn origin_of(headers: &HeaderMap) -> Result<Option<String>, &'static str> {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("a request may carry only one `Origin` header");
    }
    let origin = value
        .to_str()
        .map_err(|_| "the `Origin` header is not UTF-8")?;
    Ok(Some(origin.to_owned()))
}

/// The authority a request names: its `Host` header, or the HTTP/2 authority.
fn authority_of(request: &Request) -> Option<String> {
    request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or_else(|| request.uri().authority().map(ToString::to_string))
}

/// The answer to a CORS preflight from an allowed origin.
fn preflight(origin: &str) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let Ok(origin) = HeaderValue::from_str(origin) else {
        return ApiError::forbidden("that origin may not call this host").into_response();
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("authorization, content-type, x-pairing-secret"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("origin"));
    response
}

/// The one value of a header, when it is present exactly once.
fn single_header(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok().map(str::to_owned)
}

/// The bearer token a request carries, if any.
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = single_header(headers, header::AUTHORIZATION.as_str())?;
    value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .map(str::to_owned)
}

/// Authenticates one request and puts the device in its extensions.
async fn authenticate(state: &HostState, request: &mut Request) -> Result<AuthPrincipal, Response> {
    let token = bearer_token(request.headers()).ok_or_else(|| {
        ApiError::unauthorized("an `Authorization: Bearer` token is required").into_response()
    })?;
    let principal = state
        .auth
        .authenticate_bearer(&token)
        .await
        .ok_or_else(|| {
            ApiError::unauthorized("that token is not valid for this host").into_response()
        })?;
    request.extensions_mut().insert(principal.clone());
    Ok(principal)
}

/// Lets only a paired `presence` device through.
async fn require_presence(
    State(state): State<Arc<HostState>>,
    mut request: Request,
    next: Next,
) -> Response {
    match authenticate(&state, &mut request).await {
        Ok(principal) if principal.is_presence() => next.run(request).await,
        Ok(principal) => ApiError::forbidden(format!(
            "{} holds no presence role, so it may not call this route",
            principal.client_id
        ))
        .into_response(),
        Err(response) => response,
    }
}

/// Lets a `presence` or a `node` through: the short-lived blob routes.
async fn require_any_role(
    State(state): State<Arc<HostState>>,
    mut request: Request,
    next: Next,
) -> Response {
    match authenticate(&state, &mut request).await {
        Ok(_) => next.run(request).await,
        Err(response) => response,
    }
}

/// The pairing secret a poll carries.
pub fn pairing_secret(headers: &HeaderMap) -> ApiResult<String> {
    single_header(headers, PAIRING_SECRET_HEADER)
        .ok_or_else(|| ApiError::unauthorized("the pairing claim secret is required"))
}

/// The device a request carries, when it may hold the `presence` role.
///
/// Most presence routes are covered by [`require_presence`] as a middleware;
/// this is for the one path that also serves an unauthenticated read.
pub async fn presence_of(state: &HostState, headers: &HeaderMap) -> ApiResult<AuthPrincipal> {
    let token = bearer_token(headers)
        .ok_or_else(|| ApiError::unauthorized("an `Authorization: Bearer` token is required"))?;
    let principal = state
        .auth
        .authenticate_bearer(&token)
        .await
        .ok_or_else(|| ApiError::unauthorized("that token is not valid for this host"))?;
    if !principal.is_presence() {
        return Err(ApiError::forbidden(format!(
            "{} holds no presence role, so it may not call this route",
            principal.client_id
        )));
    }
    Ok(principal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderName;

    #[test]
    fn only_one_bearer_header_is_trusted() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_token(&headers), None);
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc"),
        );
        assert_eq!(bearer_token(&headers), Some("abc".to_owned()));
        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer other"),
        );
        assert_eq!(bearer_token(&headers), None, "a repeated header is refused");
    }

    #[test]
    fn the_pairing_secret_is_read_from_its_own_header() {
        let mut headers = HeaderMap::new();
        assert!(pairing_secret(&headers).is_err());
        headers.insert(
            HeaderName::from_static("x-pairing-secret"),
            HeaderValue::from_static("secret"),
        );
        let secret = headers
            .get(PAIRING_SECRET_HEADER)
            .and_then(|value| value.to_str().ok());
        assert_eq!(secret, Some("secret"));
        assert_eq!(pairing_secret(&headers).expect("a secret"), "secret");
    }

    #[test]
    fn a_preflight_names_the_allowed_headers_and_never_a_wildcard() {
        let response = preflight("https://app.example.com");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("https://app.example.com")
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .and_then(|value| value.to_str().ok()),
            Some("true"),
            "a preflight carries the same credentials flag as a real answer"
        );
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .and_then(|value| value.to_str().ok()),
            Some("authorization, content-type, x-pairing-secret")
        );
    }

    #[test]
    fn at_most_one_utf8_origin_is_accepted() {
        let mut headers = HeaderMap::new();
        assert_eq!(origin_of(&headers), Ok(None));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://a.example.com"),
        );
        assert_eq!(
            origin_of(&headers),
            Ok(Some("https://a.example.com".to_owned()))
        );
        headers.append(
            header::ORIGIN,
            HeaderValue::from_static("https://b.example.com"),
        );
        assert!(
            origin_of(&headers).is_err(),
            "two origins are refused instead of collapsed into none"
        );

        let mut opaque = HeaderMap::new();
        opaque.insert(
            header::ORIGIN,
            HeaderValue::from_bytes(b"\xff\xfe").expect("a header value"),
        );
        assert!(
            origin_of(&opaque).is_err(),
            "an origin that is not UTF-8 is refused, not ignored"
        );
    }
}
