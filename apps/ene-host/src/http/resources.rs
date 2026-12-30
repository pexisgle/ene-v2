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
//! body: a route whose path already names the item reads the body as a JSON
//! object, fills that one field in (the path wins over a body field of the same
//! name) and deserializes the protocol's own request from it.

use crate::error::{ApiError, ApiResult};
use crate::state::HostState;
use axum::{
    Json,
    extract::{FromRequest, FromRequestParts, Path, Query, Request, State},
    http::{StatusCode, request::Parts},
};
use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::{
    AUDIT_V1, AuditListRequest, MEMORY_V1, MemoryDeleteRequest, MemoryListRequest,
    MemoryUpdateRequest, MindUpdateRequest, SCHEDULE_V1, SKILL_V1, ScheduleDeleteRequest,
    ScheduleSaveRequest, SkillDeleteRequest, SkillSaveRequest, audit_actions, memory_actions,
    schedule_actions, skill_actions,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A JSON body whose refusal is the typed [`ApiError`] every other route sends.
///
/// Axum's own `Json` rejection is a plain-text `400` or `422`, which a settings
/// screen cannot read: a body it sent with a field missing, or a revision it
/// left out, must come back as `{"error": {"reason": "invalid_input", ...}}`
/// like every other refusal.
#[derive(Debug)]
pub struct ApiJson<T>(pub T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(ApiError::invalid("body", rejection.body_text())),
        }
    }
}

/// A query string whose refusal is the typed [`ApiError`], so `?limit=abc`
/// answers the reason instead of a plain-text `400`.
#[derive(Debug)]
pub struct ApiQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(Self(value)),
            Err(rejection) => Err(ApiError::invalid("query", rejection.body_text())),
        }
    }
}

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
async fn dispatch_typed<T: serde::Serialize>(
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

/// The typed request of one standard action, with the id the path names filled
/// in: the path always wins over a body field of the same name.
fn with_path<T: DeserializeOwned>(body: &Value, field: &str, id: &str) -> ApiResult<T> {
    let Some(mut object) = body.as_object().cloned() else {
        return Err(ApiError::invalid("body", "a JSON object is required"));
    };
    object.insert(field.to_owned(), Value::String(id.to_owned()));
    serde_json::from_value(Value::Object(object))
        .map_err(|error| ApiError::invalid("body", error.to_string()))
}

/// Refuses a body that leaves one required field out, naming it, as a body of
/// a type that insisted on it would.
fn required(body: &Value, field: &str) -> ApiResult<()> {
    if body.get(field).is_some_and(|value| !value.is_null()) {
        Ok(())
    } else {
        Err(ApiError::invalid(field, format!("{field} is required")))
    }
}

/// `GET /v1/memories` and `GET /v1/memories?q=`: page through the memories.
pub async fn list_memories(
    State(state): State<Arc<HostState>>,
    ApiQuery(request): ApiQuery<MemoryListRequest>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(&state, MEMORY_V1, memory_actions::LIST, &request).await
}

/// `PUT /v1/memories/{id}`: edit one memory or premise memo.
pub async fn put_memory(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<Value>,
) -> ApiResult<Json<Value>> {
    let request: MemoryUpdateRequest = with_path(&body, "id", &id)?;
    dispatch_typed(&state, MEMORY_V1, memory_actions::UPDATE, &request).await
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

/// `PUT /v1/mind/{companion_id}`: save the companion's `Mind`.
///
/// The revision is required: defaulting it to `0` would send an edit based on
/// nothing and come back as a misleading `409 changed_elsewhere`.
pub async fn put_mind(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<CompanionId>,
    ApiJson(body): ApiJson<Value>,
) -> ApiResult<Json<Value>> {
    required(&body, "base_revision")?;
    let request: MindUpdateRequest = with_path(&body, "companion_id", companion_id.as_str())?;
    dispatch_typed(&state, MEMORY_V1, memory_actions::MIND_UPDATE, &request).await
}

/// `GET /v1/skills`: every saved `SKILL.md` document.
pub async fn list_skills(
    State(state): State<Arc<HostState>>,
    ApiQuery(query): ApiQuery<BTreeMap<String, String>>,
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

/// `PUT /v1/skills/{name}`: create or overwrite one `SKILL.md` document.
pub async fn put_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
    ApiJson(body): ApiJson<Value>,
) -> ApiResult<Json<Value>> {
    let request: SkillSaveRequest = with_path(&body, "name", &name)?;
    dispatch_typed(&state, SKILL_V1, skill_actions::SAVE, &request).await
}

/// The query of `DELETE /v1/skills/{name}`: which set of skills to remove it
/// from, when the person keeps more than one.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SkillDeleteQuery {
    #[serde(default)]
    context: Option<String>,
}

/// `DELETE /v1/skills/{name}`: remove one `SKILL.md` document.
pub async fn delete_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
    ApiQuery(query): ApiQuery<SkillDeleteQuery>,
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
    ApiQuery(query): ApiQuery<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        SCHEDULE_V1,
        schedule_actions::LIST,
        query_params(query),
    )
    .await
}

/// `PUT /v1/schedules/{id}`: create or overwrite one schedule.
pub async fn put_schedule(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<Value>,
) -> ApiResult<Json<Value>> {
    // A schedule saved without saying is on: one the person adds is meant to run.
    let mut body = body;
    if let Some(object) = body.as_object_mut() {
        object.entry("enabled").or_insert(Value::Bool(true));
    }
    let request: ScheduleSaveRequest = with_path(&body, "id", &id)?;
    dispatch_typed(&state, SCHEDULE_V1, schedule_actions::SAVE, &request).await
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
    ApiQuery(request): ApiQuery<AuditListRequest>,
) -> ApiResult<Json<Value>> {
    dispatch_typed(&state, AUDIT_V1, audit_actions::LIST, &request).await
}
