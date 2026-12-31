//! The Axum middlewares of the `/v1/*` surface, installed by
//! [`super::super::http`].
//!
//! The pipeline runs in three layers:
//!
//! 1. [`guard`] runs first on every request: it enforces the `Host` / `Origin`
//!    rules of [`super::guard`], answers `OPTIONS` preflights with strict CORS
//!    headers, and echoes `Access-Control-Allow-Origin` for listed origins
//!    only — never `*`.
//! 2. [`require_any_role`] / [`require_presence`] then authenticate the
//!    `Authorization: Bearer` token against [`super::AuthStore`] and translate
//!    a missing, unknown or under-roled token into the typed `ErrorResponse`
//!    the clients already parse.
//! 3. An accepted request carries its [`super::AuthPrincipal`] as an Axum
//!    `Extension`, which the handlers extract.
//!
//! [`bearer_token`] and [`pairing_secret`] read the two credential headers for
//! the places that authenticate outside this pipeline: the Control WS upgrade
//! and the pairing poll.

use super::super::error::{ApiError, ApiResult};
use super::super::state::HostState;
use super::guard::HostGuard;
use super::{AuthPrincipal, PAIRING_SECRET_HEADER};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

/// Enforces the `Host` and `Origin` rules and answers `OPTIONS` preflights with
/// strict CORS headers. Nothing else runs before this.
///
/// The `Host` check runs before the `OPTIONS` shortcut, so a preflight is
/// judged exactly as the call it stands in for.
pub async fn guard(State(state): State<Arc<HostState>>, request: Request, next: Next) -> Response {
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
fn judged(guard: &HostGuard, request: &Request) -> ApiResult<Option<String>> {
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

/// The pairing secret a poll carries.
pub fn pairing_secret(headers: &HeaderMap) -> ApiResult<String> {
    single_header(headers, PAIRING_SECRET_HEADER)
        .ok_or_else(|| ApiError::unauthorized("the pairing claim secret is required"))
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
