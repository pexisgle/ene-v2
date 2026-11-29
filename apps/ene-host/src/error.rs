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
        return match source.status().map(|status| status.as_u16()) {
            Some(401) => ConnectError::unauthenticated("provider rejected credentials"),
            Some(403) => ConnectError::permission_denied("provider denied access"),
            Some(429) => ConnectError::resource_exhausted("provider rate limit reached"),
            _ => ConnectError::unavailable("configured provider unavailable"),
        };
    }
    tracing::warn!("host operation failed");
    ConnectError::internal("host operation failed")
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
