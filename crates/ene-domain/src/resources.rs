//! The typed request / response DTOs of the standard resources (`/v1/memories`,
//! `/v1/mind`, `/v1/skills`, `/v1/schedules`, `/v1/audit` and the matching
//! `action_sets`, `docs/design/plugins.md` 3-6). The settings screen renders
//! its fixed pages from these shapes, so a third-party memory, skill, schedule
//! or audit plugin can replace the built-in one and the same page keeps
//! working.
//!
//! These are pure data: they live in `ene-domain` so `ene-protocol` (HTTP),
//! `ene-plugin-abi` (plugin actions) and the host all name one type, and they
//! derive [`utoipa::ToSchema`] for the OpenAPI document.

use crate::id::{CompanionId, MessageId};
use crate::safety::Answerer;
use crate::types::Risk;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

/// Which long-term knowledge one memory item belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// An episodic memory of one companion or shared between companions.
    Episodic,
    /// The shared objective-facts premise memo (`Shared`).
    PremiseShared,
    /// The per-companion relationship premise memo (`Companion`).
    PremiseCompanion,
    /// A `Growth` note about how the companion has changed.
    Growth,
}

/// One memory, premise memo or `Growth` note as the settings screen shows
/// and edits it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MemoryItem {
    pub id: String,
    pub kind: MemoryKind,
    /// The companion this item belongs to; absent for shared items.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
    pub text: String,
    /// `0` means forgotten (excluded from recall); usually `2..=9`.
    #[serde(default)]
    pub importance: Option<f64>,
    /// The messages this item was built from.
    #[serde(default)]
    pub source_message_ids: Vec<MessageId>,
    pub created_at: String,
    pub updated_at: String,
    /// Bumped on every update; updates carrying a stale revision lose to the
    /// person's direct edit.
    #[serde(default)]
    pub revision: u64,
}

/// The request of `memory.list`: filter, full-text search and paging.
///
/// The full-text search parameter is documented as `query`; the wire also
/// accepts the `q` alias (`#[serde(alias = "q")]`), which OpenAPI does not
/// model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MemoryListRequest {
    #[serde(default)]
    pub kind: Option<MemoryKind>,
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
    #[serde(default, alias = "q")]
    pub query: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    /// The `next_cursor` of a previous page.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// The response of `memory.list`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MemoryListResponse {
    #[serde(default)]
    pub items: Vec<MemoryItem>,
    /// Present when more pages exist.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// The request of `memory.update`. Absent fields stay unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MemoryUpdateRequest {
    pub id: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub importance: Option<f64>,
    /// The revision the edit is based on (optimistic lock).
    #[serde(default)]
    pub base_revision: Option<u64>,
}

/// The request of `memory.delete`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MemoryDeleteRequest {
    pub id: String,
}

/// The companion's current `Mind`: emotion, relationship, tendency and
/// interest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MindState {
    pub companion_id: CompanionId,
    pub emotion: String,
    pub relationship: String,
    pub tendency: String,
    pub interest: String,
    /// Bumped on every update; used as the optimistic lock.
    pub revision: u64,
    pub updated_at: String,
}

/// The request of `mind.update`. Absent areas stay unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MindUpdateRequest {
    pub companion_id: CompanionId,
    #[serde(default)]
    pub emotion: Option<String>,
    #[serde(default)]
    pub relationship: Option<String>,
    #[serde(default)]
    pub tendency: Option<String>,
    #[serde(default)]
    pub interest: Option<String>,
    /// The revision the update is based on (optimistic lock).
    pub base_revision: u64,
}

/// One `SKILL.md` document as listed by `skill.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SkillSummary {
    pub name: String,
    /// The one-line summary injected into work session prompts.
    pub description: String,
    /// The work context the skill is bound to; absent for global skills.
    #[serde(default)]
    pub context: Option<String>,
    pub updated_at: String,
}

/// One `SKILL.md` document as read by `skill.get` and written by
/// `skill.save`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SkillDocument {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    /// The markdown body of the `SKILL.md` file.
    pub body: String,
    pub updated_at: String,
}

/// The response of `skill.list`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SkillListResponse {
    #[serde(default)]
    pub skills: Vec<SkillSummary>,
}

/// The request of `skill.save`: creates or overwrites one document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SkillSaveRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    pub body: String,
}

/// The request of `skill.delete`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct SkillDeleteRequest {
    pub name: String,
    #[serde(default)]
    pub context: Option<String>,
}

/// One schedule as listed by `schedule.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ScheduleEntry {
    pub id: String,
    pub title: String,
    /// When it fires: an ISO 8601 datetime for a one-shot schedule or a cron
    /// expression for a repeating one.
    pub run_at: String,
    /// The stimulus text delivered when the schedule fires.
    pub text: String,
    /// How long a missed firing stays deliverable.
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    pub enabled: bool,
    pub created_at: String,
    /// The companion the schedule fires for; absent for a host-wide one.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
}

/// The response of `schedule.list`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ScheduleListResponse {
    #[serde(default)]
    pub entries: Vec<ScheduleEntry>,
}

/// The request of `schedule.save`. An absent `id` creates a new schedule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ScheduleSaveRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    pub run_at: String,
    pub text: String,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    pub enabled: bool,
    /// The companion the schedule is for; absent keeps the stored binding.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
}

/// The request of `schedule.delete`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ScheduleDeleteRequest {
    pub id: String,
}

/// How one audited tool call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuditDecision {
    Allowed,
    Denied,
    /// The tool run itself failed.
    Failed,
    /// It never ran because it was cancelled.
    Cancelled,
}

/// One audit log entry as listed by `audit.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AuditEntry {
    pub id: String,
    pub created_at: String,
    pub tool_name: String,
    /// Who the call targeted, e.g. a plugin id or a node client id.
    pub target: String,
    pub decision: AuditDecision,
    #[serde(default)]
    pub reason: Option<String>,
    pub risk: Risk,
    #[serde(default)]
    pub command: bool,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Who answered the confirmation the call waited on, when it waited on one.
    #[serde(default)]
    pub answerer: Option<Answerer>,
}

/// The request of `audit.list`: newest first, paged.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AuditListRequest {
    #[serde(default)]
    pub limit: Option<u32>,
    /// The `next_cursor` of a previous page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Only entries at or after this ISO 8601 timestamp.
    #[serde(default)]
    pub since: Option<String>,
}

/// The response of `audit.list`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AuditListResponse {
    #[serde(default)]
    pub entries: Vec<AuditEntry>,
    /// Present when more pages exist.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_memory_list_request_defaults_and_accepts_the_q_alias() -> anyhow::Result<()> {
        let request: MemoryListRequest = serde_json::from_value(json!({}))?;
        assert_eq!(request, MemoryListRequest::default());
        assert_eq!(request.query, None);
        assert_eq!(request.kind, None);

        let request: MemoryListRequest = serde_json::from_value(json!({ "q": "tea" }))?;
        assert_eq!(request.query, Some("tea".to_owned()));
        let request: MemoryListRequest = serde_json::from_value(json!({ "query": "tea" }))?;
        assert_eq!(
            serde_json::to_value(&request)?["query"],
            json!("tea"),
            "serialization uses the canonical name"
        );
        Ok(())
    }

    #[test]
    fn rows_written_before_a_field_existed_still_read() -> anyhow::Result<()> {
        // A host-wide schedule declares no companion.
        let schedule: ScheduleEntry = serde_json::from_value(json!({
            "id": "s2",
            "title": "backup",
            "run_at": "0 3 * * *",
            "text": "Back up now.",
            "enabled": true,
            "created_at": "2026-01-01T00:00:00Z",
        }))?;
        assert_eq!(schedule.companion_id, None);
        assert_eq!(schedule.ttl_seconds, None);

        // An entry written before the answerer existed still reads.
        let audit: AuditEntry = serde_json::from_value(json!({
            "id": "a2",
            "created_at": "2026-01-01T00:00:00Z",
            "tool_name": "workspace.write",
            "target": "core",
            "decision": "allowed",
            "risk": "mutating",
        }))?;
        assert_eq!(audit.answerer, None);
        assert_eq!(audit.decision, AuditDecision::Allowed);
        Ok(())
    }

    #[test]
    fn a_skill_and_a_memory_keep_their_documented_names() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::to_value(MemoryKind::PremiseCompanion)?,
            json!("premise_companion")
        );
        assert_eq!(
            serde_json::to_value(AuditDecision::Cancelled)?,
            json!("cancelled")
        );
        let save = SkillSaveRequest {
            name: "build".to_owned(),
            description: None,
            context: Some("ene".to_owned()),
            body: "# Build\ncargo build".to_owned(),
        };
        let value = serde_json::to_value(&save)?;
        assert_eq!(value["body"], json!("# Build\ncargo build"));
        assert_eq!(serde_json::from_value::<SkillSaveRequest>(value)?, save);
        Ok(())
    }

    #[test]
    fn list_requests_document_the_canonical_query_param_names() -> anyhow::Result<()> {
        use utoipa::IntoParams;

        // utoipa emits the serde field name, so the search parameter is
        // documented as `query`; the `q` alias stays a wire-only convenience.
        let params = MemoryListRequest::into_params(|| None);
        let names: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["kind", "companion_id", "query", "limit", "cursor"]);
        assert!(
            params
                .iter()
                .all(|p| p.parameter_in == utoipa::openapi::path::ParameterIn::Query)
        );

        let params = AuditListRequest::into_params(|| None);
        let names: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["limit", "cursor", "since"]);
        Ok(())
    }
}
