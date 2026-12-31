//! The `/v1/*` HTTP surface: one thin Axum router over the kernel, the token
//! store and the blob stores, per `docs/api.md` section 5.
//!
//! Every route is either public (`/v1/health`, the pairing reads and writes of a
//! device that has no token yet), open to both roles (the short-lived blobs) or
//! `presence` only. The middlewares keep those tables in one place: [`guard`]
//! enforces the `Host` / `Origin` and strict CORS rules before anything else
//! runs, and [`require_presence`] / [`require_any_role`] translate a missing or
//! insufficient token into the typed `ErrorResponse` the clients already parse.

pub mod chat;
pub mod clients;
pub mod companions;
pub mod media;
pub mod pairings;
pub mod plugins;
pub mod providers;
pub mod resources;
pub mod settings;

use super::error::{ApiError, ApiResult};
use super::state::HostState;
use crate::auth::{AuthPrincipal, PAIRING_SECRET_HEADER};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use ene_protocol::envelope::SUPPORTED_VERSIONS;
use ene_protocol::http::HealthResponse;
use std::sync::Arc;

/// The `?companion_id=` of `DELETE /v1/plugins/{id}/data` and the body of
/// `POST /v1/history/erase`: one companion's data, or every companion's when
/// absent.
#[derive(Debug, Default, serde::Deserialize)]
pub struct CompanionQuery {
    /// Erase only the data derived from this companion.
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

/// The whole `/v1/*` app.
pub fn router(state: Arc<HostState>) -> Router {
    let open = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/pairings", post(pairings::create_pairing))
        .route(
            "/v1/pairings/{pairing_id}",
            get(pairings::poll_pairing).delete(pairings::cancel_pairing),
        )
        // The socket authenticates itself: its upgrade header or its `hello`
        // carries the token, so it is not behind a role middleware.
        .route("/v1/ws/control", get(super::ws::control));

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
        .route("/v1/clients", get(clients::list_clients))
        .route("/v1/clients/{client_id}", delete(clients::revoke_client))
        .route("/v1/nodes", get(clients::list_nodes))
        .route("/v1/nodes/{client_id}", put(clients::set_node_enabled))
        .route(
            "/v1/companions/{companion_id}",
            put(companions::put_companion).delete(companions::delete_companion),
        )
        .route(
            "/v1/companions/{companion_id}/call",
            post(companions::call_companion),
        )
        .route(
            "/v1/companions/{companion_id}/dismiss",
            post(companions::dismiss_companion),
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
        .route("/v1/history/erase", post(chat::erase_history))
        .route(
            "/v1/connections/{connection_id}",
            put(providers::put_connection).delete(providers::delete_connection),
        )
        .route(
            "/v1/connections/{connection_id}/probe",
            post(providers::probe_connection),
        )
        .route(
            "/v1/models/assignments",
            put(providers::put_model_assignments),
        )
        .route("/v1/usage", get(providers::usage))
        .route(
            "/v1/providers/{connection_id}/models",
            get(providers::provider_models),
        )
        .route("/v1/plugins", get(plugins::list_plugins))
        .route("/v1/plugins/{plugin_id}", put(plugins::put_plugin))
        .route(
            "/v1/plugins/{plugin_id}/action",
            post(plugins::plugin_action),
        )
        .route(
            "/v1/plugins/{plugin_id}/data",
            delete(plugins::erase_plugin_data),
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
/// judged exactly as the call it stands in for.
async fn guard(State(state): State<Arc<HostState>>, request: Request, next: Next) -> Response {
    let guard = &state.guard;
    let origin = match judged(guard, &request) {
        Ok(origin) => origin,
        Err(refusal) => return refusal.into_response(),
    };
    if request.method() == Method::OPTIONS {
        return match guard.cors_origin(origin.as_deref()) {
            Some(origin) => preflight(origin),
            None => ApiError::forbidden("that origin may not call this host").into_response(),
        };
    }
    let response = next.run(request).await;
    if !response.status().is_success() {
        tracing::debug!(status = response.status().as_u16(), "a request was refused");
    }
    with_cors(response, guard.cors_origin(origin.as_deref()))
}

/// The `Origin` a request names, once the `Host` and `Origin` rules allow it:
/// one `Origin` at most, naming this host, and from a loopback or listed origin.
fn judged(guard: &crate::auth::HostGuard, request: &Request) -> ApiResult<Option<String>> {
    let origin = origin_of(request.headers())?;
    let Some(authority) = authority_of(request) else {
        return Err(ApiError::forbidden("the request named no host"));
    };
    if !guard.accepts_host(&authority) {
        return Err(ApiError::forbidden(format!("{authority} is not this host")));
    }
    if request.method() != Method::OPTIONS
        && let Some(origin) = &origin
        && !guard.accepts_origin(origin)
    {
        return Err(ApiError::forbidden(format!(
            "{origin} may not call this host"
        )));
    }
    Ok(origin)
}

/// The one `Origin` a request names, or `None` when it names none.
///
/// Two `Origin` headers, or one that is not UTF-8, is an error rather than a
/// `None`: a browser never sends either, and collapsing them would let a caller
/// choose which of its origins it is judged by.
fn origin_of(headers: &HeaderMap) -> ApiResult<Option<String>> {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ApiError::forbidden(
            "a request may carry only one `Origin` header",
        ));
    }
    let origin = value
        .to_str()
        .map_err(|_| ApiError::forbidden("the `Origin` header is not UTF-8"))?;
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

/// The answer to a CORS preflight from an allowed origin: the headers a real
/// answer carries, plus the methods and headers this host serves.
fn preflight(origin: &str) -> Response {
    let Ok(origin) = HeaderValue::from_str(origin) else {
        return ApiError::forbidden("that origin may not call this host").into_response();
    };
    let mut response = StatusCode::NO_CONTENT.into_response();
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

/// Adds the CORS headers a browser may read, for an origin the person listed.
/// Only such an origin is echoed, so `*` can never appear.
fn with_cors(mut response: Response, origin: Option<&str>) -> Response {
    let Some(origin) = origin else {
        return response;
    };
    let Ok(value) = HeaderValue::from_str(origin) else {
        return response;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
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

/// The device a request carries, from its bearer token.
async fn authenticate(state: &HostState, headers: &HeaderMap) -> ApiResult<AuthPrincipal> {
    let token = bearer_token(headers)
        .ok_or_else(|| ApiError::unauthorized("an `Authorization: Bearer` token is required"))?;
    state
        .auth
        .authenticate_bearer(&token)
        .await
        .ok_or_else(|| ApiError::unauthorized("that token is not valid for this host"))
}

/// The same device, refused when it holds no `presence` role.
fn as_presence(principal: AuthPrincipal) -> ApiResult<AuthPrincipal> {
    if principal.is_presence() {
        Ok(principal)
    } else {
        Err(ApiError::forbidden(format!(
            "{} holds no presence role, so it may not call this route",
            principal.client_id
        )))
    }
}

/// Lets only a paired `presence` device through.
async fn require_presence(
    State(state): State<Arc<HostState>>,
    mut request: Request,
    next: Next,
) -> Response {
    match authenticate(&state, request.headers())
        .await
        .and_then(as_presence)
    {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(refusal) => refusal.into_response(),
    }
}

/// Lets a `presence` or a `node` through: the short-lived blob routes.
async fn require_any_role(
    State(state): State<Arc<HostState>>,
    mut request: Request,
    next: Next,
) -> Response {
    match authenticate(&state, request.headers()).await {
        Ok(principal) => {
            request.extensions_mut().insert(principal);
            next.run(request).await
        }
        Err(refusal) => refusal.into_response(),
    }
}

/// The pairing secret a poll carries.
pub fn pairing_secret(headers: &HeaderMap) -> ApiResult<String> {
    single_header(headers, PAIRING_SECRET_HEADER)
        .ok_or_else(|| ApiError::unauthorized("the pairing claim secret is required"))
}

/// The device a request carries, when it may hold the `presence` role.
///
/// Most presence routes are covered by [`require_presence`]; this is for the one
/// path that also serves an unauthenticated read.
pub async fn presence_of(state: &HostState, headers: &HeaderMap) -> ApiResult<AuthPrincipal> {
    as_presence(authenticate(state, headers).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
