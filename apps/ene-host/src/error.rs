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
// The error is taken by value so call sites can use `map_err(rpc)`, which needs
// a `fn(anyhow::Error) -> ConnectError`. The closure form would be
// `map_err(|error| rpc(error))` at every one of them.
#[allow(clippy::needless_pass_by_value)]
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
