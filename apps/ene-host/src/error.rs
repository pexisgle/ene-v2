use connectrpc::{ConnectError, ErrorCode};
use ene_rpc::ErrorReason as Reason;
use std::fmt::{self, Display, Formatter};

#[derive(Debug)]
pub(crate) struct ApiError(pub ErrorCode, pub &'static str);

impl Display for ApiError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.1)
    }
}

impl std::error::Error for ApiError {}

/// A refusal the client explains in its own words. It reaches the client as
/// an `ErrorDetail`; the English text only goes to logs and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rejected(pub Reason);

impl Rejected {
    pub(crate) fn status(self) -> (ErrorCode, &'static str) {
        match self.0 {
            Reason::ChangedElsewhere => {
                (ErrorCode::Aborted, "the setting changed since it was read")
            }
            Reason::CompanionTalking => (ErrorCode::Aborted, "companion has an active turn"),
            Reason::CompanionWorking => (ErrorCode::Aborted, "companion has running work"),
            Reason::NameRequired => (ErrorCode::InvalidArgument, "name required"),
            Reason::InvalidEndpoint => (
                ErrorCode::InvalidArgument,
                "provider endpoint must be HTTPS or local HTTP without query or fragment",
            ),
            Reason::IncompleteConnection => (
                ErrorCode::InvalidArgument,
                "incomplete provider configuration",
            ),
            Reason::OptionsNotObject => (
                ErrorCode::InvalidArgument,
                "provider options must be a JSON object",
            ),
            Reason::ProfileTooLarge => {
                (ErrorCode::InvalidArgument, "profile must fit within 16 KiB")
            }
            Reason::InvalidCompanion => (ErrorCode::InvalidArgument, "invalid companion settings"),
            Reason::ModelRequired => (
                ErrorCode::InvalidArgument,
                "model role must be assigned once",
            ),
            Reason::ProviderNotFound => (ErrorCode::NotFound, "provider not found"),
            Reason::InvalidRule => (
                ErrorCode::InvalidArgument,
                "valid rule operation and pattern required",
            ),
            Reason::KeychainUnavailable => {
                (ErrorCode::FailedPrecondition, "system keychain unavailable")
            }
            Reason::InvalidPlugin => (
                ErrorCode::InvalidArgument,
                "the archive holds no valid plugin",
            ),
            Reason::PluginTooLarge => (
                ErrorCode::InvalidArgument,
                "the plugin archive is too large",
            ),
            Reason::ProviderRejectedCredentials => {
                (ErrorCode::Unauthenticated, "provider rejected credentials")
            }
            Reason::ProviderDenied => (ErrorCode::PermissionDenied, "provider denied access"),
            Reason::ProviderRateLimited => {
                (ErrorCode::ResourceExhausted, "provider rate limit reached")
            }
            Reason::ProviderRejectedRequest => (
                ErrorCode::FailedPrecondition,
                "provider rejected the request; check the model and its options",
            ),
            Reason::ProviderHasNoModel => (
                ErrorCode::NotFound,
                "provider has no such model or endpoint",
            ),
            Reason::ProviderUnavailable | Reason::Unspecified => {
                (ErrorCode::Unavailable, "configured provider unavailable")
            }
            // An install failure the client explains with its own words.
            Reason::Cancelled => (ErrorCode::Canceled, "the install was cancelled"),
            Reason::ChecksumMismatch => (
                ErrorCode::DataLoss,
                "downloaded file does not match its published checksum",
            ),
            Reason::DiskFull => (
                ErrorCode::ResourceExhausted,
                "not enough free disk space for the local models",
            ),
            Reason::MemoryInsufficient => (
                ErrorCode::ResourceExhausted,
                "this machine has too little memory for the chosen roles",
            ),
            Reason::DownloadUnreachable => (ErrorCode::Unavailable, "download source unreachable"),
            Reason::ServerStartFailed => (
                ErrorCode::Unavailable,
                "local server failed to start; the model may not fit in memory",
            ),
            Reason::Busy => (ErrorCode::Aborted, "another local runtime job is running"),
            Reason::NoPrebuiltServer => (
                ErrorCode::FailedPrecondition,
                "no prebuilt server for this platform",
            ),
            Reason::InstallFailed => (ErrorCode::Internal, "the local install failed"),
        }
    }
}

impl Display for Rejected {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.status().1)
    }
}

impl std::error::Error for Rejected {}

pub(crate) fn reject(reason: Reason) -> anyhow::Error {
    Rejected(reason).into()
}

/// Maps a host failure into the Connect status the client sees.
#[expect(clippy::needless_pass_by_value, reason = "used as a map_err callback")]
pub(crate) fn rpc(error: anyhow::Error) -> ConnectError {
    if let Some(ApiError(code, message)) = error.downcast_ref() {
        return ConnectError::new(*code, *message);
    }
    let rejected = error.downcast_ref::<Rejected>().copied().or_else(|| {
        error
            .downcast_ref::<reqwest::Error>()
            .map(|source| status_error(source.status()))
    });
    if let Some(rejected) = rejected {
        let (code, message) = rejected.status();
        let detail = ene_rpc::ErrorDetail {
            reason: rejected.0.into(),
            ..Default::default()
        };
        return ConnectError::new(code, message).with_detail(
            connectrpc::ErrorDetail::from_message(ene_rpc::ERROR_DETAIL, &detail),
        );
    }
    tracing::warn!("host operation failed");
    ConnectError::internal("host operation failed")
}

/// What a provider's HTTP status means to the client. The reasons are fixed,
/// so neither the provider's reply nor a credential reaches a diagnostic.
pub(crate) fn status_error(status: Option<http::StatusCode>) -> Rejected {
    Rejected(match status {
        Some(http::StatusCode::UNAUTHORIZED) => Reason::ProviderRejectedCredentials,
        Some(http::StatusCode::FORBIDDEN) => Reason::ProviderDenied,
        Some(http::StatusCode::TOO_MANY_REQUESTS) => Reason::ProviderRateLimited,
        // The provider is up but will not take this request as built: a model
        // or option it does not support, so retrying the same request fails
        // the same way.
        Some(
            http::StatusCode::BAD_REQUEST
            | http::StatusCode::UNPROCESSABLE_ENTITY
            | http::StatusCode::PAYLOAD_TOO_LARGE,
        ) => Reason::ProviderRejectedRequest,
        Some(http::StatusCode::NOT_FOUND) => Reason::ProviderHasNoModel,
        _ => Reason::ProviderUnavailable,
    })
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

/// What the model reads when a tool call fails, which is also what the history
/// keeps of it. A host refusal carries fixed text that says what to do instead;
/// any other failure stays generic, since its chain may hold details the model
/// should not repeat.
pub(crate) fn tool_failure(error: &anyhow::Error) -> String {
    error.downcast_ref::<ApiError>().map_or_else(
        || String::from("Operation failed or was refused."),
        |error| format!("Operation failed or was refused: {}", error.1),
    )
}

#[cfg(test)]
#[test]
fn a_rejected_request_is_told_apart_from_an_unavailable_provider() {
    let code = |status: u16| {
        status_error(http::StatusCode::from_u16(status).ok())
            .status()
            .0
    };
    assert_eq!(code(400), ErrorCode::FailedPrecondition);
    assert_eq!(code(422), ErrorCode::FailedPrecondition);
    assert_eq!(code(404), ErrorCode::NotFound);
    assert_eq!(code(401), ErrorCode::Unauthenticated);
    assert_eq!(code(500), ErrorCode::Unavailable);
    assert_eq!(status_error(None).status().0, ErrorCode::Unavailable);
}
