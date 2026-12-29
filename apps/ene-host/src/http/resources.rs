#![forbid(unsafe_code)]

//! The typed standard resource routes: thin faces over whichever enabled plugin
//! declares the `action_sets` behind them ([plugins](docs/design/plugins.md)
//! 3-6, [api](docs/api.md) 5).
//!
//! Nothing is stored and no dialogue is written here. Each handler turns its
//! path, query and body into the params of one standard action and lets the
//! kernel find the plugin: a page whose capability the person turned off
//! answers `409 plugin_disabled` instead of an empty list, so the screen can say
//! why it is empty rather than pretending there is nothing to show.
//!
//! The params are the typed DTOs of `ene_plugin_abi::actions`, never a free-form
//! body: a route whose path already names the item fills that one field in, and
//! the plugin reads the same shape whichever client called it.

use crate::error::{ApiError, ApiResult};
use crate::state::HostState;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::{
    AUDIT_V1, AuditListRequest, MEMORY_V1, MemoryDeleteRequest, MemoryListRequest,
    MemoryUpdateRequest, MindUpdateRequest, SCHEDULE_V1, SKILL_V1, ScheduleDeleteRequest,
    ScheduleSaveRequest, SkillDeleteRequest, SkillSaveRequest, audit_actions, memory_actions,
    schedule_actions, skill_actions,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Runs one standard action against the plugin that provides its set.
async fn dispatch(
    state: &HostState,
    set: &str,
    action: &str,
    params: Value,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        state
            .kernel
            .dispatch_action_set(set, action, params)
            .await?,
    ))
}

/// Runs one standard action with a typed request as its params.
async fn dispatch_typed<T: Serialize>(
    state: &HostState,
    set: &str,
    action: &str,
    request: &T,
) -> ApiResult<Json<Value>> {
    let params =
        serde_json::to_value(request).map_err(|error| ApiError::internal(error.to_string()))?;
    dispatch(state, set, action, params).await
}

/// A query string as the params object a plugin action reads.
fn query_params(query: BTreeMap<String, String>) -> Value {
    Value::Object(
        query
            .into_iter()
            .map(|(name, value)| (name, Value::String(value)))
            .collect::<Map<String, Value>>(),
    )
}

/// `GET /v1/memories` and `GET /v1/memories?q=`: page through the memories.
pub async fn list_memories(
    State(state): State<Arc<HostState>>,
    Query(request): Query<MemoryListRequest>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(&state, MEMORY_V1, memory_actions::LIST, &request).await
}

/// The body of `PUT /v1/memories/{id}`: what the person may change about one
/// memory, and the revision the screen was showing.
#[derive(Debug, Default, Deserialize)]
pub struct MemoryUpdateBody {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    importance: Option<f64>,
    #[serde(default)]
    base_revision: Option<u64>,
}

impl MemoryUpdateBody {
    /// The request of `memory.update` for the memory the path names. A body that
    /// leaves the revision out says it was not read from a revision, which the
    /// plugin may accept or refuse.
    fn request(self, id: String) -> MemoryUpdateRequest {
        MemoryUpdateRequest {
            id,
            text: self.text,
            importance: self.importance,
            base_revision: self.base_revision,
        }
    }
}

/// `PUT /v1/memories/{id}`: edit one memory or premise memo.
pub async fn put_memory(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    Json(body): Json<MemoryUpdateBody>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(&state, MEMORY_V1, memory_actions::UPDATE, &body.request(id)).await
}

/// `DELETE /v1/memories/{id}`: forget one memory or premise memo.
pub async fn delete_memory(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    dispatch_typed(
        &state,
        MEMORY_V1,
        memory_actions::DELETE,
        &MemoryDeleteRequest { id },
    )
    .await
    .map(|_| StatusCode::NO_CONTENT)
}

/// `GET /v1/mind/{companion_id}`: the companion's current `Mind`.
pub async fn get_mind(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<CompanionId>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        MEMORY_V1,
        memory_actions::MIND_GET,
        serde_json::json!({ "companion_id": companion_id }),
    )
    .await
}

/// The body of `PUT /v1/mind/{companion_id}`: the four facets of `Mind`, and the
/// revision the screen was showing.
#[derive(Debug, Default, Deserialize)]
pub struct MindUpdateBody {
    #[serde(default)]
    emotion: Option<String>,
    #[serde(default)]
    relationship: Option<String>,
    #[serde(default)]
    tendency: Option<String>,
    #[serde(default)]
    interest: Option<String>,
    /// `0` when the caller read no revision, which the plugin may refuse.
    #[serde(default)]
    base_revision: u64,
}

impl MindUpdateBody {
    /// The request of `mind.update` for the companion the path names.
    fn request(self, companion_id: CompanionId) -> MindUpdateRequest {
        MindUpdateRequest {
            companion_id,
            emotion: self.emotion,
            relationship: self.relationship,
            tendency: self.tendency,
            interest: self.interest,
            base_revision: self.base_revision,
        }
    }
}

/// `PUT /v1/mind/{companion_id}`: save the companion's `Mind`.
pub async fn put_mind(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<CompanionId>,
    Json(body): Json<MindUpdateBody>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(
        &state,
        MEMORY_V1,
        memory_actions::MIND_UPDATE,
        &body.request(companion_id),
    )
    .await
}

/// `GET /v1/skills`: every saved `SKILL.md` document.
pub async fn list_skills(
    State(state): State<Arc<HostState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    dispatch(&state, SKILL_V1, skill_actions::LIST, query_params(query)).await
}

/// `GET /v1/skills/{name}`: one `SKILL.md` document.
pub async fn get_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        SKILL_V1,
        skill_actions::GET,
        serde_json::json!({ "name": name }),
    )
    .await
}

/// The body of `PUT /v1/skills/{name}`: the document itself.
#[derive(Debug, Default, Deserialize)]
pub struct SkillSaveBody {
    #[serde(default)]
    description: Option<String>,
    /// Which set of skills it belongs to; absent is the host's own.
    #[serde(default)]
    context: Option<String>,
    body: String,
}

impl SkillSaveBody {
    /// The request of `skill.save` for the skill the path names.
    fn request(self, name: String) -> SkillSaveRequest {
        SkillSaveRequest {
            name,
            description: self.description,
            context: self.context,
            body: self.body,
        }
    }
}

/// `PUT /v1/skills/{name}`: create or overwrite one `SKILL.md` document.
pub async fn put_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
    Json(body): Json<SkillSaveBody>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(&state, SKILL_V1, skill_actions::SAVE, &body.request(name)).await
}

/// The query of `DELETE /v1/skills/{name}`: which set of skills to remove it
/// from, when the person keeps more than one.
#[derive(Debug, Default, Deserialize)]
pub struct SkillDeleteQuery {
    #[serde(default)]
    context: Option<String>,
}

/// `DELETE /v1/skills/{name}`: remove one `SKILL.md` document.
pub async fn delete_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
    Query(query): Query<SkillDeleteQuery>,
) -> ApiResult<StatusCode> {
    dispatch_typed(
        &state,
        SKILL_V1,
        skill_actions::DELETE,
        &SkillDeleteRequest {
            name,
            context: query.context,
        },
    )
    .await
    .map(|_| StatusCode::NO_CONTENT)
}

/// `GET /v1/schedules`: every saved schedule.
pub async fn list_schedules(
    State(state): State<Arc<HostState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        SCHEDULE_V1,
        schedule_actions::LIST,
        query_params(query),
    )
    .await
}

/// Whether a schedule saved without saying is on: a schedule the person adds is
/// meant to run.
fn enabled_by_default() -> bool {
    true
}

/// The body of `PUT /v1/schedules/{id}`: when to speak, what to say, and how
/// long the news stays worth delivering.
#[derive(Debug, Default, Deserialize)]
pub struct ScheduleSaveBody {
    title: String,
    run_at: String,
    text: String,
    #[serde(default)]
    ttl_seconds: Option<u64>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
}

impl ScheduleSaveBody {
    /// The request of `schedule.save` for the schedule the path names.
    fn request(self, id: String) -> ScheduleSaveRequest {
        ScheduleSaveRequest {
            id: Some(id),
            title: self.title,
            run_at: self.run_at,
            text: self.text,
            ttl_seconds: self.ttl_seconds,
            enabled: self.enabled,
        }
    }
}

/// `PUT /v1/schedules/{id}`: create or overwrite one schedule.
pub async fn put_schedule(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    Json(body): Json<ScheduleSaveBody>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(
        &state,
        SCHEDULE_V1,
        schedule_actions::SAVE,
        &body.request(id),
    )
    .await
}

/// `DELETE /v1/schedules/{id}`: remove one schedule.
pub async fn delete_schedule(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    dispatch_typed(
        &state,
        SCHEDULE_V1,
        schedule_actions::DELETE,
        &ScheduleDeleteRequest { id },
    )
    .await
    .map(|_| StatusCode::NO_CONTENT)
}

/// `GET /v1/audit`: page through the audit log.
pub async fn list_audit(
    State(state): State<Arc<HostState>>,
    Query(request): Query<AuditListRequest>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(&state, AUDIT_V1, audit_actions::LIST, &request).await
}
