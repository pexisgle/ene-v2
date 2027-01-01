//! The standard `action_sets` of a host plugin (`docs/design/plugins.md` 3-6):
//! their keys, action names, the typed failure and the params/result codec.
//! The typed request / response DTOs themselves are pure data and live in
//! [`ene_domain::resources`]; they are re-exported here so existing callers
//! keep one import path.

pub use ene_domain::resources::{
    AuditDecision, AuditEntry, AuditListRequest, AuditListResponse, MemoryDeleteRequest,
    MemoryItem, MemoryKind, MemoryListRequest, MemoryListResponse, MemoryUpdateRequest, MindState,
    MindUpdateRequest, ScheduleDeleteRequest, ScheduleEntry, ScheduleListResponse,
    ScheduleSaveRequest, SkillDeleteRequest, SkillDocument, SkillListResponse, SkillSaveRequest,
    SkillSummary,
};
use serde::{Deserialize, Serialize};

/// The `action_sets` key for episodic memory, premise memos, `Growth` and
/// `Mind`.
pub const MEMORY_V1: &str = "memory.v1";
/// The `action_sets` key for `SKILL.md` documents.
pub const SKILL_V1: &str = "skill.v1";
/// The `action_sets` key for schedules.
pub const SCHEDULE_V1: &str = "schedule.v1";
/// The `action_sets` key for the audit log.
pub const AUDIT_V1: &str = "audit.v1";

/// The standard action names of [`MEMORY_V1`].
pub mod memory_actions {
    /// Search and page through memories and premise memos.
    pub const LIST: &str = "memory.list";
    /// Edit one memory or premise memo.
    pub const UPDATE: &str = "memory.update";
    /// Delete one memory or premise memo.
    pub const DELETE: &str = "memory.delete";
    /// Read the companion's current `Mind`.
    pub const MIND_GET: &str = "mind.get";
    /// Update the companion's current `Mind`.
    pub const MIND_UPDATE: &str = "mind.update";
}

/// The standard action names of [`SKILL_V1`].
pub mod skill_actions {
    /// List the saved `SKILL.md` documents.
    pub const LIST: &str = "skill.list";
    /// Read one `SKILL.md` document.
    pub const GET: &str = "skill.get";
    /// Create or overwrite one `SKILL.md` document.
    pub const SAVE: &str = "skill.save";
    /// Delete one `SKILL.md` document.
    pub const DELETE: &str = "skill.delete";
}

/// The standard action names of [`SCHEDULE_V1`].
pub mod schedule_actions {
    /// List the schedules.
    pub const LIST: &str = "schedule.list";
    /// Create or overwrite one schedule.
    pub const SAVE: &str = "schedule.save";
    /// Delete one schedule.
    pub const DELETE: &str = "schedule.delete";
}

/// The standard action names of [`AUDIT_V1`].
pub mod audit_actions {
    /// Page through the audit log.
    pub const LIST: &str = "audit.list";
}

/// The typed failure of a standard `action_sets` call. The host translates
/// it into the HTTP status of the route the call came in on, so a plugin
/// answers with this instead of a bare string.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionError {
    /// The named item does not exist.
    NotFound(String),
    /// The item changed since the caller read it (a stale revision).
    ChangedElsewhere(String),
    /// The request itself is unusable.
    InvalidInput {
        /// The field that is wrong, when one field is to blame.
        field: Option<String>,
        /// What is wrong with the input.
        message: String,
    },
}

impl ActionError {
    /// A `NotFound` error with `message`.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    /// A `ChangedElsewhere` error with `message`.
    #[must_use]
    pub fn changed_elsewhere(message: impl Into<String>) -> Self {
        Self::ChangedElsewhere(message.into())
    }

    /// An `InvalidInput` error blaming `field`.
    #[must_use]
    pub fn invalid(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::InvalidInput {
            field: Some(field.into()),
            message: message.into(),
        }
    }

    /// An `InvalidInput` error no single field is to blame for.
    #[must_use]
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput {
            field: None,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message) => write!(formatter, "not found: {message}"),
            Self::ChangedElsewhere(message) => {
                write!(formatter, "changed elsewhere: {message}")
            }
            Self::InvalidInput {
                field: Some(field),
                message,
            } => write!(formatter, "invalid input for {field}: {message}"),
            Self::InvalidInput {
                field: None,
                message,
            } => write!(formatter, "invalid input: {message}"),
        }
    }
}

impl std::error::Error for ActionError {}

/// Reads one action's `params` as the typed request it carries.
///
/// A page that sends a field the request does not have is an unusable request,
/// not a plugin failure, so the error names `params` and the host answers 400.
pub fn decode_params<T: serde::de::DeserializeOwned>(
    params: serde_json::Value,
) -> Result<T, ActionError> {
    serde_json::from_value(params)
        .map_err(|error| ActionError::invalid("params", error.to_string()))
}

/// Writes one action's answer as the JSON the page reads.
///
/// An answer that cannot be written is the plugin's own failure, so the error
/// keeps no `ActionError` kind and the host answers it as unavailable.
pub fn encode_result<T: serde::Serialize>(
    value: &T,
) -> Result<serde_json::Value, crate::rpc::ActionRpcError> {
    serde_json::to_value(value)
        .map_err(|error| crate::rpc::ActionRpcError::Remote(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_action_error_keeps_its_kind_and_message() {
        let cases = [
            (
                ActionError::not_found("memory m1"),
                ActionError::NotFound("memory m1".to_owned()),
                "not found: memory m1",
            ),
            (
                ActionError::changed_elsewhere("memory m1"),
                ActionError::ChangedElsewhere("memory m1".to_owned()),
                "changed elsewhere: memory m1",
            ),
            (
                ActionError::invalid("importance", "must be 0..=9"),
                ActionError::InvalidInput {
                    field: Some("importance".to_owned()),
                    message: "must be 0..=9".to_owned(),
                },
                "invalid input for importance: must be 0..=9",
            ),
            (
                ActionError::invalid_input("bad cursor"),
                ActionError::InvalidInput {
                    field: None,
                    message: "bad cursor".to_owned(),
                },
                "invalid input: bad cursor",
            ),
        ];
        for (made, expected, message) in cases {
            let error: anyhow::Error = made.into();
            assert_eq!(error.downcast_ref::<ActionError>(), Some(&expected));
            assert_eq!(error.to_string(), message);
        }
    }
}
