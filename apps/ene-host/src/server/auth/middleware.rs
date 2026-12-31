//! The Axum middlewares of the `/v1/*` surface, installed by
//! [`super::super::http`].
//!
//! The pipeline runs in three layers:
//!
//! 1. [`guard`] runs first on every request: it enforces the `Host` / `Origin`
//!    rules of [`super::guard`] — a DNS-rebinding guard that refuses unknown
//!    hosts, `0.0.0.0`, repeated or unlisted origins, on every method.
//! 2. [`cors_layer`] answers `OPTIONS` preflights and echoes
//!    `Access-Control-Allow-Origin` for the listed origins only — never `*`.
//! 3. [`require_any_role`] / [`require_presence`] then authenticate the
//!    `Authorization: Bearer` token against [`super::AuthStore`] and translate
//!    a missing, unknown or under-roled token into the typed `ErrorResponse`
//!    the clients already parse. An accepted request carries its
//!    [`super::AuthPrincipal`] as an Axum `Extension`, which the handlers
//!    extract.
//!
//! [`trace_layer`] wraps the whole router in request spans that log only the
//! method, URI, version, status and latency — never header values.
//!
//! [`bearer_token`] reads the credential header for the place that
//! authenticates outside this pipeline: the Control WS upgrade.

use super::super::error::{ApiError, ApiResult};
use super::super::state::HostState;
use super::AuthPrincipal;
use super::guard::HostGuard;
use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use headers::{Authorization, HeaderMapExt, authorization::Bearer};
use std::sync::Arc;
use std::time::Duration;
use tower_http::classify::{ServerErrorsAsFailures, SharedClassifier};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;

/// The strict CORS answers of `docs/api.md` 2-2, delegated to
/// `tower_http::cors::CorsLayer`: preflights are answered here, and only an
/// origin the person listed is ever echoed, so `*` can never appear.
pub fn cors_layer(allowed_origins: &[String]) -> CorsLayer {
    let origins = allowed_origins
        .iter()
        .filter_map(|origin| HeaderValue::from_str(origin).ok())
        // A wildcard would both panic `AllowOrigin::list` and defeat the
        // allowlist, so it is skipped like any other unusable entry.
        .filter(|value| value.as_bytes() != b"*")
        .collect::<Vec<_>>();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_credentials(true)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .max_age(Duration::from_secs(600))
}

/// The request tracing of the whole `/v1/*` surface, delegated to
/// `tower_http::trace::TraceLayer`. The default spans and callbacks of
/// `TraceLayer::new_for_http()` carry only the method, URI, version, response
/// status and latency — never header values, so an `Authorization`
/// credential cannot reach the log through it.
pub fn trace_layer() -> TraceLayer<SharedClassifier<ServerErrorsAsFailures>> {
    TraceLayer::new_for_http()
}

/// Enforces the `Host` and `Origin` rules: a DNS-rebinding guard that runs
/// before anything else, on every method. CORS answers themselves are
/// [`cors_layer`]'s job.
pub async fn guard(State(state): State<Arc<HostState>>, request: Request, next: Next) -> Response {
    if let Err(refusal) = judged(&state.guard, &request) {
        return refusal.into_response();
    }
    next.run(request).await
}

/// The rules one request must satisfy: one `Origin` at most, a `Host` that
/// names this machine, and an origin that is loopback or listed — on every
/// method, so an unlisted origin is refused even on an `OPTIONS` preflight.
fn judged(guard: &HostGuard, request: &Request) -> ApiResult<()> {
    let origin = origin_of(request.headers())?;
    let Some(authority) = authority_of(request) else {
        return Err(ApiError::forbidden("the request named no host"));
    };
    if !guard.accepts_host(&authority) {
        return Err(ApiError::forbidden(format!("{authority} is not this host")));
    }
    if let Some(origin) = &origin
        && !guard.accepts_origin(origin)
    {
        return Err(ApiError::forbidden(format!(
            "{origin} may not call this host"
        )));
    }
    Ok(())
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

/// The bearer token a request carries, if any.
///
/// Exactly one `Authorization` header is trusted: a repeated header is
/// refused rather than collapsed, so a caller cannot choose which credential
/// is read. The value must decode as a `Bearer` credential with a non-empty
/// token; anything else — a missing header, another scheme, a malformed
/// value — reads as no token.
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return None;
    }
    let auth = headers.typed_get::<Authorization<Bearer>>()?;
    let token = auth.token();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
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
pub async fn require_presence(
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
pub async fn require_any_role(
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

    #[test]
    fn malformed_or_non_bearer_authorization_headers_are_refused() {
        let mut headers = HeaderMap::new();
        for value in [
            "Bearer",
            "Bearer ",
            "bearer",
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==",
            "Token abc",
            "Bearer\tabc",
        ] {
            headers.insert(header::AUTHORIZATION, HeaderValue::from_static(value));
            assert_eq!(
                bearer_token(&headers),
                None,
                "`{value}` is not a bearer credential"
            );
        }
    }
}
