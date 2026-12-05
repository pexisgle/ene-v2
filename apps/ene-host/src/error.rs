use connectrpc::{ConnectError, ErrorCode};
use std::fmt::{self, Display, Formatter};

#[derive(Debug)]
pub(crate) struct ApiError(pub ErrorCode, pub &'static str);

impl Display for ApiError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.1)
    }
}

impl std::error::Error for ApiError {}

/// Maps a host failure into the Connect status the client sees.
#[expect(clippy::needless_pass_by_value, reason = "used as a map_err callback")]
pub(crate) fn rpc(error: anyhow::Error) -> ConnectError {
    if let Some(ApiError(code, message)) = error.downcast_ref() {
        return ConnectError::new(*code, *message);
    }
    if let Some(source) = error.downcast_ref::<reqwest::Error>() {
        let ApiError(code, message) = status_error(source.status());
        return ConnectError::new(code, message);
    }
    tracing::warn!("host operation failed");
    ConnectError::internal("host operation failed")
}

/// What a provider's HTTP status means to the client. The messages are fixed,
/// so neither the provider's reply nor a credential reaches a diagnostic.
pub(crate) fn status_error(status: Option<http::StatusCode>) -> ApiError {
    match status {
        Some(http::StatusCode::UNAUTHORIZED) => {
            ApiError(ErrorCode::Unauthenticated, "provider rejected credentials")
        }
        Some(http::StatusCode::FORBIDDEN) => {
            ApiError(ErrorCode::PermissionDenied, "provider denied access")
        }
        Some(http::StatusCode::TOO_MANY_REQUESTS) => {
            ApiError(ErrorCode::ResourceExhausted, "provider rate limit reached")
        }
        // The provider is up but will not take this request as built: a model
        // or option it does not support, so retrying the same request fails
        // the same way.
        Some(
            http::StatusCode::BAD_REQUEST
            | http::StatusCode::UNPROCESSABLE_ENTITY
            | http::StatusCode::PAYLOAD_TOO_LARGE,
        ) => ApiError(
            ErrorCode::FailedPrecondition,
            "provider rejected the request; check the model and its options",
        ),
        Some(http::StatusCode::NOT_FOUND) => ApiError(
            ErrorCode::NotFound,
            "provider has no such model or endpoint",
        ),
        _ => ApiError(ErrorCode::Unavailable, "configured provider unavailable"),
    }
}

pub(crate) fn invalid(message: &'static str) -> anyhow::Error {
    ApiError(ErrorCode::InvalidArgument, message).into()
}

pub(crate) fn conflict(message: &'static str) -> anyhow::Error {
    ApiError(ErrorCode::Aborted, message).into()
}

pub(crate) fn missing(message: &'static str) -> anyhow::Error {
    ApiError(ErrorCode::NotFound, message).into()
}

pub(crate) fn denied(message: &'static str) -> anyhow::Error {
    ApiError(ErrorCode::PermissionDenied, message).into()
}

#[cfg(test)]
#[test]
fn a_rejected_request_is_told_apart_from_an_unavailable_provider() {
    let code = |status: u16| status_error(http::StatusCode::from_u16(status).ok()).0;
    assert_eq!(code(400), ErrorCode::FailedPrecondition);
    assert_eq!(code(422), ErrorCode::FailedPrecondition);
    assert_eq!(code(404), ErrorCode::NotFound);
    assert_eq!(code(401), ErrorCode::Unauthenticated);
    assert_eq!(code(500), ErrorCode::Unavailable);
    assert_eq!(status_error(None).0, ErrorCode::Unavailable);
}
