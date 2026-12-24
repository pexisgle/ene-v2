//! How a failure leaves the host: as a status with its own words, or as a reason
//! the client explains in its own.

use connectrpc::{ConnectError, ErrorCode};
pub(crate) use ene_rpc::ErrorReason as Reason;
use std::{
    borrow::Cow,
    fmt::{self, Display, Formatter},
};

/// A failure the client sees as it was written. An owned text may name what the
/// person typed, so only a fixed one is ever logged.
#[derive(Debug)]
pub(crate) struct ApiError(pub ErrorCode, pub Cow<'static, str>);

impl Display for ApiError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.1)
    }
}

impl std::error::Error for ApiError {}

/// A refusal the client explains in its own words, from its reason alone. The
/// English text is fixed: it goes to the logs, and to a companion whose tool or
/// work was refused.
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
            Reason::ModelUnassigned => (
                ErrorCode::FailedPrecondition,
                "no model is assigned to this role",
            ),
            Reason::ProviderDisabled => (
                ErrorCode::FailedPrecondition,
                "the connection is turned off",
            ),
            Reason::ContextExceeded => (
                ErrorCode::ResourceExhausted,
                "the input exceeds the model's context; a model with a longer one can take it",
            ),
            Reason::ToolRoundsSpent => (
                ErrorCode::ResourceExhausted,
                "every tool round was used up; the calls made so far may have taken effect",
            ),
            Reason::CallAsText => (
                ErrorCode::FailedPrecondition,
                "the model wrote a tool call as words; another model may call tools properly",
            ),
            Reason::InvalidValue => (
                ErrorCode::InvalidArgument,
                "a value is not one its field takes",
            ),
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

/// The refusal behind a failure: a reason the host gave, or what the status of a
/// provider's reply means.
pub(crate) fn rejection(error: &anyhow::Error) -> Option<Rejected> {
    error.downcast_ref().copied().or_else(|| {
        let reply = error.downcast_ref::<reqwest::Error>()?;
        Some(status_error(reply.status()))
    })
}

/// What a refusal says to the model that reads it. `None` for any other failure,
/// whose chain may hold details nothing should repeat.
pub(crate) fn refusal(error: &anyhow::Error) -> Option<Cow<'static, str>> {
    match error.downcast_ref() {
        Some(ApiError(_, text)) => Some(text.clone()),
        None => Some(rejection(error)?.status().1.into()),
    }
}

/// Maps a host failure into the Connect status the client sees.
#[expect(clippy::needless_pass_by_value, reason = "used as a map_err callback")]
pub(crate) fn rpc(error: anyhow::Error) -> ConnectError {
    if let Some(ApiError(code, message)) = error.downcast_ref() {
        return ConnectError::new(*code, message.to_string());
    }
    if let Some(rejected) = rejection(&error) {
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

pub(crate) fn invalid(message: impl Into<Cow<'static, str>>) -> anyhow::Error {
    ApiError(ErrorCode::InvalidArgument, message.into()).into()
}

/// Refuses a value a person filled in. `why` names its field for the logs, and
/// never says what was typed.
pub(crate) fn unfit(why: impl Display + Send + Sync + 'static) -> anyhow::Error {
    reject(Reason::InvalidValue).context(why)
}

pub(crate) fn conflict(message: &'static str) -> anyhow::Error {
    ApiError(ErrorCode::Aborted, message.into()).into()
}

pub(crate) fn missing(message: &'static str) -> anyhow::Error {
    ApiError(ErrorCode::NotFound, message.into()).into()
}

pub(crate) fn denied(message: &'static str) -> anyhow::Error {
    ApiError(ErrorCode::PermissionDenied, message.into()).into()
}

/// The argument an action requires, refused by the message that names it.
pub(crate) fn required<T>(value: Option<T>, refused: &'static str) -> Result<T, anyhow::Error> {
    value.ok_or_else(|| invalid(refused))
}

/// What the model reads when a tool call fails, which is also what the history
/// keeps of it.
pub(crate) fn tool_failure(error: &anyhow::Error) -> String {
    refusal(error).map_or_else(
        || String::from("Operation failed or was refused."),
        |text| format!("Operation failed or was refused: {text}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejected_request_is_told_apart_from_an_unavailable_provider() {
        for (status, code) in [
            (Some(400), ErrorCode::FailedPrecondition),
            (Some(422), ErrorCode::FailedPrecondition),
            (Some(404), ErrorCode::NotFound),
            (Some(401), ErrorCode::Unauthenticated),
            (Some(500), ErrorCode::Unavailable),
            (None, ErrorCode::Unavailable),
        ] {
            let status = status.and_then(|status| http::StatusCode::from_u16(status).ok());
            assert_eq!(status_error(status).status().0, code, "{status:?}");
        }
    }
}
