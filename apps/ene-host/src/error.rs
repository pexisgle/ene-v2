#![forbid(unsafe_code)]

//! One typed refusal, ready for either transport.
//!
//! Every failure the host reports to a client is an [`ApiError`]: one stable
//! [`ErrorReason`] for the wire, an HTTP status for the `/v1/*` routes, and a
//! developer-facing sentence that never carries a credential. A WebSocket
//! rejection reuses the same payload inside an `error` frame.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use ene_domain::types::ErrorReason;
use ene_host_kernel::KernelError;
use ene_protocol::control::ErrorPayload;
use ene_protocol::http::ErrorResponse;
use ene_store::StoreError;

/// One refusal: the status the HTTP route answers with and the typed payload
/// the body (or the WebSocket `error` frame) carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    /// The HTTP status this refusal maps to.
    pub status: StatusCode,
    /// The typed payload both transports send.
    pub payload: ErrorPayload,
}

impl ApiError {
    /// A refusal of `reason`, answered with `status`.
    pub fn new(status: StatusCode, reason: ErrorReason, message: impl Into<String>) -> Self {
        Self {
            status,
            payload: ErrorPayload {
                reason,
                message: message.into(),
                field: None,
                supported_versions: None,
            },
        }
    }

    /// The caller is not the device or role it claims to be.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, ErrorReason::Unauthorized, message)
    }

    /// The role or the state forbids this call.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, ErrorReason::Forbidden, message)
    }

    /// What the call names does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, ErrorReason::NotFound, message)
    }

    /// A page cursor named a message that is no longer in the log, so the
    /// client reads the history again (`docs/api.md` 3-1).
    pub fn cursor_gone(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GONE, ErrorReason::CursorGone, message)
    }

    /// A value broke its declaration; `field` names it.
    pub fn invalid(field: impl Into<String>, message: impl Into<String>) -> Self {
        let mut error = Self::new(StatusCode::BAD_REQUEST, ErrorReason::InvalidInput, message);
        error.payload.field = Some(field.into());
        error
    }

    /// The write was based on a revision that has moved since.
    pub fn changed_elsewhere(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, ErrorReason::ChangedElsewhere, message)
    }

    /// The current state does not allow the call.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, ErrorReason::Conflict, message)
    }

    /// Too many attempts from one source.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorReason::RateLimited,
            message,
        )
    }

    /// Something the call needs is missing or down.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorReason::Unavailable,
            message,
        )
    }

    /// Anything unexpected.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorReason::Internal,
            message,
        )
    }

    /// The payload this refusal travels as inside an `error` frame.
    pub fn into_payload(self) -> ErrorPayload {
        self.payload
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorResponse {
            error: self.payload,
        };
        (self.status, Json(body)).into_response()
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {:?}: {}",
            self.status.as_u16(),
            self.payload.reason,
            self.payload.message
        )
    }
}

impl std::error::Error for ApiError {}

impl From<KernelError> for ApiError {
    fn from(error: KernelError) -> Self {
        Self {
            status: status_of(error.reason),
            payload: ErrorPayload {
                reason: error.reason,
                message: error.message,
                field: error.field,
                supported_versions: None,
            },
        }
    }
}

impl From<StoreError> for ApiError {
    /// Storage failures are translated by the kernel's own mapping, so both
    /// transports name one reason.
    fn from(error: StoreError) -> Self {
        Self::from(KernelError::from(error))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::internal(error.to_string())
    }
}

/// The HTTP status one reason answers with.
pub fn status_of(reason: ErrorReason) -> StatusCode {
    match reason {
        ErrorReason::Unauthorized => StatusCode::UNAUTHORIZED,
        ErrorReason::Forbidden => StatusCode::FORBIDDEN,
        ErrorReason::NotFound => StatusCode::NOT_FOUND,
        ErrorReason::CursorGone => StatusCode::GONE,
        ErrorReason::InvalidInput | ErrorReason::UnsupportedVersion => StatusCode::BAD_REQUEST,
        ErrorReason::ChangedElsewhere
        | ErrorReason::Conflict
        | ErrorReason::NotPresent
        | ErrorReason::PluginDisabled => StatusCode::CONFLICT,
        ErrorReason::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        ErrorReason::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        ErrorReason::Timeout => StatusCode::GATEWAY_TIMEOUT,
        ErrorReason::ProviderAuth => StatusCode::BAD_GATEWAY,
        ErrorReason::ContextOverflow | ErrorReason::UnsupportedInput => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        ErrorReason::PartialEraseFailed | ErrorReason::Internal => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// The result of one `/v1/*` handler.
pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_refusals_keep_their_reason_status_and_field() {
        let error = ApiError::from(KernelError::invalid("slot", "slot must not be empty"));
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.payload.reason, ErrorReason::InvalidInput);
        assert_eq!(error.payload.field.as_deref(), Some("slot"));

        let forbidden = ApiError::from(KernelError::forbidden("no presence role"));
        assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
        assert_eq!(forbidden.payload.reason, ErrorReason::Forbidden);

        let moved = ApiError::from(StoreError::RevisionMismatch {
            expected: 1,
            actual: Some(2),
        });
        assert_eq!(moved.status, StatusCode::CONFLICT);
        assert_eq!(moved.payload.reason, ErrorReason::ChangedElsewhere);
    }

    #[test]
    fn every_reason_has_one_status() {
        let expected = [
            (ErrorReason::Unauthorized, StatusCode::UNAUTHORIZED),
            (ErrorReason::Forbidden, StatusCode::FORBIDDEN),
            (ErrorReason::NotFound, StatusCode::NOT_FOUND),
            (ErrorReason::CursorGone, StatusCode::GONE),
            (ErrorReason::InvalidInput, StatusCode::BAD_REQUEST),
            (ErrorReason::UnsupportedVersion, StatusCode::BAD_REQUEST),
            (ErrorReason::ChangedElsewhere, StatusCode::CONFLICT),
            (ErrorReason::Conflict, StatusCode::CONFLICT),
            (ErrorReason::NotPresent, StatusCode::CONFLICT),
            (ErrorReason::PluginDisabled, StatusCode::CONFLICT),
            (ErrorReason::RateLimited, StatusCode::TOO_MANY_REQUESTS),
            (ErrorReason::Unavailable, StatusCode::SERVICE_UNAVAILABLE),
            (ErrorReason::Timeout, StatusCode::GATEWAY_TIMEOUT),
            (ErrorReason::ProviderAuth, StatusCode::BAD_GATEWAY),
            (
                ErrorReason::ContextOverflow,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ErrorReason::UnsupportedInput,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ErrorReason::PartialEraseFailed,
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (ErrorReason::Internal, StatusCode::INTERNAL_SERVER_ERROR),
        ];
        for (reason, status) in expected {
            assert_eq!(status_of(reason), status, "{reason:?} answers {status}");
        }
        assert_eq!(
            ErrorReason::CursorGone,
            serde_json::from_value::<ErrorReason>(serde_json::json!("cursor_gone"))
                .expect("the reason travels as its snake_case name")
        );
    }

    #[test]
    fn a_gone_cursor_is_a_410_rather_than_a_404() {
        let error = ApiError::cursor_gone("the message is no longer in the log");
        assert_eq!(error.status, StatusCode::GONE);
        assert_eq!(error.payload.reason, ErrorReason::CursorGone);
    }
}
