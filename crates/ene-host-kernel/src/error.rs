//! Why a kernel command was refused.
//!
//! Every failure the kernel reports is a [`KernelError`]: one stable
//! [`ErrorReason`] for the wire boundary, one human sentence, and the field
//! that broke when there is one. Storage failures are translated here, so no
//! `rusqlite` or `ene-store` type ever reaches the host app.

use ene_domain::types::ErrorReason;
use ene_store::StoreError;
use std::fmt;

/// One refusal of the kernel, ready to become a typed API error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelError {
    /// The stable machine-readable reason.
    pub reason: ErrorReason,
    /// One sentence for the person or the log.
    pub message: String,
    /// The request field that broke, when the refusal is about one.
    pub field: Option<String>,
}

impl KernelError {
    fn of(reason: ErrorReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            field: None,
        }
    }

    /// The role or the state forbids this command.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::Forbidden, message)
    }

    /// What the command names does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::NotFound, message)
    }

    /// The companion is not on this device, or the device is not connected as
    /// a presence.
    pub fn not_present(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::NotPresent, message)
    }

    /// A value broke its declaration; `field` names it.
    pub fn invalid(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            reason: ErrorReason::InvalidInput,
            message: message.into(),
            field: Some(field.into()),
        }
    }

    /// The write was based on a revision that has moved since.
    pub fn changed_elsewhere(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::ChangedElsewhere, message)
    }

    /// The current state does not allow the command.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::Conflict, message)
    }

    /// Something the command needs is missing or down.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::Unavailable, message)
    }

    /// A provider refused the key: it is wrong, expired or not allowed.
    pub fn provider_auth(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::ProviderAuth, message)
    }

    /// Too many attempts, from this source or from a provider.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::RateLimited, message)
    }

    /// The request does not fit the model's context window.
    pub fn context_overflow(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::ContextOverflow, message)
    }

    /// The provider does not serve what was asked of it.
    pub fn unsupported_input(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::UnsupportedInput, message)
    }

    /// A model or hook call was cancelled or ran out of time.
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::Timeout, message)
    }

    /// The standard resource route has no enabled plugin behind it: the person
    /// turned its `action_sets` provider off, so the route answers `409`
    /// instead of pretending the resource is empty.
    pub fn plugin_disabled(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::PluginDisabled, message)
    }

    /// An erasure could not finish everywhere; the message names what is left.
    pub fn partial_erase(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::PartialEraseFailed, message)
    }

    /// Anything unexpected.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::of(ErrorReason::Internal, message)
    }
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.field {
            Some(field) => write!(f, "{field}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for KernelError {}

impl From<StoreError> for KernelError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::RevisionMismatch { expected, actual } => {
                Self::changed_elsewhere(match actual {
                    Some(actual) => format!("based on revision {expected}, stored {actual}"),
                    None => format!("based on revision {expected}, the row is gone"),
                })
            }
            StoreError::ExternalConflict(detail) => Self::changed_elsewhere(detail),
            StoreError::NotFound(what) => Self::not_found(what),
            StoreError::Other(error) => Self::internal(error.to_string()),
        }
    }
}

/// The kernel's own result type.
pub type KernelResult<T> = Result<T, KernelError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_failures_become_typed_reasons() {
        let moved = KernelError::from(StoreError::RevisionMismatch {
            expected: 3,
            actual: Some(4),
        });
        assert_eq!(moved.reason, ErrorReason::ChangedElsewhere);
        assert!(moved.message.contains('3') && moved.message.contains('4'));

        let gone = KernelError::from(StoreError::RevisionMismatch {
            expected: 3,
            actual: None,
        });
        assert_eq!(gone.reason, ErrorReason::ChangedElsewhere);

        let external = KernelError::from(StoreError::ExternalConflict(
            "config.json changed on disk".to_owned(),
        ));
        assert_eq!(external.reason, ErrorReason::ChangedElsewhere);
        assert!(external.message.contains("config.json"));

        let missing = KernelError::from(StoreError::NotFound("companion ene".to_owned()));
        assert_eq!(missing.reason, ErrorReason::NotFound);

        let other = KernelError::from(StoreError::Other(anyhow::anyhow!("disk on fire")));
        assert_eq!(other.reason, ErrorReason::Internal);
        assert!(other.message.contains("disk on fire"));
    }

    #[test]
    fn an_invalid_value_names_its_field() {
        let error = KernelError::invalid("slot", "slot must not be empty");
        assert_eq!(error.reason, ErrorReason::InvalidInput);
        assert_eq!(error.field.as_deref(), Some("slot"));
        assert_eq!(error.to_string(), "slot: slot must not be empty");
    }
}
