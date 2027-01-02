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
//! The bodies and answers are the typed DTOs of `ene_protocol::http`, never a
//! free-form `serde_json::Value`: the path names the item, so the body omits its
//! id and the handler fills it in from the path.

use crate::server::error::{ApiError, ApiResult};
use crate::server::state::HostState;
use axum::{
    Json,
    extract::{FromRequest, FromRequestParts, Path, Query, Request, State},
    http::{StatusCode, request::Parts},
};
use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::{
    AUDIT_V1, MEMORY_V1, SCHEDULE_V1, SKILL_V1, audit_actions, memory_actions, schedule_actions,
    skill_actions,
};
use ene_protocol::http::{
    AuditListRequest, AuditListResponse, MemoryDeleteRequest, MemoryItem, MemoryListRequest,
    MemoryListResponse, MindState, PutMemoryRequest, PutMindRequest, PutScheduleRequest,
    PutSkillRequest, ScheduleDeleteRequest, ScheduleEntry, ScheduleListQuery, ScheduleListResponse,
    SkillDeleteQuery, SkillDeleteRequest, SkillDocument, SkillListQuery, SkillListResponse,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;

/// A JSON body whose refusal is the typed [`ApiError`] every other route sends.
///
/// Axum's own `Json` rejection is a plain-text `400` or `422`, which a settings
/// screen cannot read: a body it sent with a field missing, or a revision it
/// left out, must come back as `{"error": {"reason": "invalid_input", ...}}`
/// like every other refusal — and name the field it blames, as the rest of the
/// surface does.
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
            Err(rejection) => Err(blamed(rejection.body_text())),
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

/// The refusal a body that would not deserialize answers: the field serde
/// blames when it names one, the whole body otherwise.
fn blamed(message: String) -> ApiError {
    match blamed_field(&message) {
        Some(field) => ApiError::invalid(field.to_owned(), message),
        None => ApiError::invalid("body", message),
    }
}

/// The field one serde message names, when it names one: a body that leaves
/// `base_revision` out is blamed for `base_revision`, not for the whole body.
fn blamed_field(message: &str) -> Option<&str> {
    const MARKERS: [&str; 3] = ["missing field `", "unknown field `", "duplicate field `"];
    for marker in MARKERS {
        let Some(start) = message.find(marker) else {
            continue;
        };
        return message[start + marker.len()..].split('`').next();
    }
    None
}

/// Runs one standard action and reads its answer as the route's typed body.
async fn dispatch<T: DeserializeOwned>(
    state: &HostState,
    set: &str,
    action: &str,
    params: Value,
) -> ApiResult<T> {
    let answer = state
        .kernel
        .dispatch_action_set(set, action, params)
        .await?;
    serde_json::from_value(answer).map_err(|error| {
        ApiError::internal(format!("the answer to `{action}` does not fit it: {error}"))
    })
}

/// Runs one standard action whose answer this route does not carry.
async fn run(state: &HostState, set: &str, action: &str, params: Value) -> ApiResult<()> {
    state
        .kernel
        .dispatch_action_set(set, action, params)
        .await?;
    Ok(())
}

/// One typed request as the params object a plugin action reads.
fn params_of<T: Serialize>(request: &T) -> ApiResult<Value> {
    serde_json::to_value(request).map_err(|error| ApiError::internal(error.to_string()))
}

/// `GET /v1/memories` and `GET /v1/memories?q=`: page through the memories.
#[utoipa::path(
    get,
    path = "/v1/memories",
    tag = "resources",
    operation_id = "list_memories",
    security(("bearer_auth" = [])),
    params(MemoryListRequest),
    extensions(("x-ene-query-schema" = json!("MemoryListRequest"))),
    responses((
        status = 200,
        description = "One page of memories, premise memos and growth notes",
        body = MemoryListResponse
    ))
)]
pub async fn list_memories(
    State(state): State<Arc<HostState>>,
    ApiQuery(request): ApiQuery<MemoryListRequest>,
) -> ApiResult<Json<MemoryListResponse>> {
    Ok(Json(
        dispatch(
            &state,
            MEMORY_V1,
            memory_actions::LIST,
            params_of(&request)?,
        )
        .await?,
    ))
}

/// `PUT /v1/memories/{id}`: edit one memory or premise memo.
#[utoipa::path(
    put,
    path = "/v1/memories/{id}",
    tag = "resources",
    operation_id = "put_memory",
    security(("bearer_auth" = [])),
    request_body = PutMemoryRequest,
    responses((
        status = 200,
        description = "The memory as it now stands, at its next revision",
        body = MemoryItem
    ))
)]
pub async fn put_memory(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<PutMemoryRequest>,
) -> ApiResult<Json<MemoryItem>> {
    Ok(Json(
        dispatch(
            &state,
            MEMORY_V1,
            memory_actions::UPDATE,
            params_of(&request.into_update(id))?,
        )
        .await?,
    ))
}

/// `DELETE /v1/memories/{id}`: forget one memory or premise memo.
#[utoipa::path(
    delete,
    path = "/v1/memories/{id}",
    tag = "resources",
    operation_id = "delete_memory",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "The memory is forgotten"))
)]
pub async fn delete_memory(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    run(
        &state,
        MEMORY_V1,
        memory_actions::DELETE,
        params_of(&MemoryDeleteRequest { id })?,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/mind/{companion_id}`: the companion's current `Mind`.
#[utoipa::path(
    get,
    path = "/v1/mind/{companion_id}",
    tag = "resources",
    operation_id = "get_mind",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "The companion's emotion, relationship, tendency and interest",
        body = MindState
    ))
)]
pub async fn get_mind(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<String>,
) -> ApiResult<Json<MindState>> {
    dispatch(
        &state,
        MEMORY_V1,
        memory_actions::MIND_GET,
        serde_json::json!({ "companion_id": CompanionId::from(companion_id) }),
    )
    .await
    .map(Json)
}

/// `PUT /v1/mind/{companion_id}`: save the companion's `Mind`.
///
/// The revision is required: defaulting it to `0` would send an edit based on
/// nothing and come back as a misleading `409 changed_elsewhere`, so a body that
/// leaves `base_revision` out is refused, naming it.
#[utoipa::path(
    put,
    path = "/v1/mind/{companion_id}",
    tag = "resources",
    operation_id = "put_mind",
    security(("bearer_auth" = [])),
    request_body = PutMindRequest,
    responses((
        status = 200,
        description = "The mind as it now stands, at its next revision",
        body = MindState
    ))
)]
pub async fn put_mind(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<String>,
    ApiJson(request): ApiJson<PutMindRequest>,
) -> ApiResult<Json<MindState>> {
    let update = request.into_update(CompanionId::from(companion_id));
    Ok(Json(
        dispatch(
            &state,
            MEMORY_V1,
            memory_actions::MIND_UPDATE,
            params_of(&update)?,
        )
        .await?,
    ))
}

/// `GET /v1/skills`: every saved `SKILL.md` document.
#[utoipa::path(
    get,
    path = "/v1/skills",
    tag = "resources",
    operation_id = "list_skills",
    security(("bearer_auth" = [])),
    params(SkillListQuery),
    extensions(("x-ene-query-schema" = json!("SkillListQuery"))),
    responses((
        status = 200,
        description = "Every saved `SKILL.md` document",
        body = SkillListResponse
    ))
)]
pub async fn list_skills(
    State(state): State<Arc<HostState>>,
    ApiQuery(query): ApiQuery<SkillListQuery>,
) -> ApiResult<Json<SkillListResponse>> {
    Ok(Json(
        dispatch(&state, SKILL_V1, skill_actions::LIST, params_of(&query)?).await?,
    ))
}

/// `GET /v1/skills/{name}`: one `SKILL.md` document.
#[utoipa::path(
    get,
    path = "/v1/skills/{name}",
    tag = "resources",
    operation_id = "get_skill",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "The `SKILL.md` document as it was written",
        body = SkillDocument
    ))
)]
pub async fn get_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
) -> ApiResult<Json<SkillDocument>> {
    dispatch(
        &state,
        SKILL_V1,
        skill_actions::GET,
        serde_json::json!({ "name": name }),
    )
    .await
    .map(Json)
}

/// `PUT /v1/skills/{name}`: create or overwrite one `SKILL.md` document.
#[utoipa::path(
    put,
    path = "/v1/skills/{name}",
    tag = "resources",
    operation_id = "put_skill",
    security(("bearer_auth" = [])),
    request_body = PutSkillRequest,
    responses((
        status = 200,
        description = "The `SKILL.md` document as it was saved",
        body = SkillDocument
    ))
)]
pub async fn put_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
    ApiJson(request): ApiJson<PutSkillRequest>,
) -> ApiResult<Json<SkillDocument>> {
    Ok(Json(
        dispatch(
            &state,
            SKILL_V1,
            skill_actions::SAVE,
            params_of(&request.into_save(name))?,
        )
        .await?,
    ))
}

/// `DELETE /v1/skills/{name}`: remove one `SKILL.md` document.
#[utoipa::path(
    delete,
    path = "/v1/skills/{name}",
    tag = "resources",
    operation_id = "delete_skill",
    security(("bearer_auth" = [])),
    params(SkillDeleteQuery),
    extensions(("x-ene-query-schema" = json!("SkillDeleteQuery"))),
    responses((status = 204, description = "The document is gone"))
)]
pub async fn delete_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
    ApiQuery(query): ApiQuery<SkillDeleteQuery>,
) -> ApiResult<StatusCode> {
    run(
        &state,
        SKILL_V1,
        skill_actions::DELETE,
        params_of(&SkillDeleteRequest {
            name,
            context: query.context,
        })?,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/schedules`: every saved schedule.
#[utoipa::path(
    get,
    path = "/v1/schedules",
    tag = "resources",
    operation_id = "list_schedules",
    security(("bearer_auth" = [])),
    params(ScheduleListQuery),
    extensions(("x-ene-query-schema" = json!("ScheduleListQuery"))),
    responses((
        status = 200,
        description = "Every saved schedule",
        body = ScheduleListResponse
    ))
)]
pub async fn list_schedules(
    State(state): State<Arc<HostState>>,
    ApiQuery(query): ApiQuery<ScheduleListQuery>,
) -> ApiResult<Json<ScheduleListResponse>> {
    Ok(Json(
        dispatch(
            &state,
            SCHEDULE_V1,
            schedule_actions::LIST,
            params_of(&query)?,
        )
        .await?,
    ))
}

/// `PUT /v1/schedules/{id}`: create or overwrite one schedule.
#[utoipa::path(
    put,
    path = "/v1/schedules/{id}",
    tag = "resources",
    operation_id = "put_schedule",
    security(("bearer_auth" = [])),
    request_body = PutScheduleRequest,
    responses((
        status = 200,
        description = "The schedule as it was saved",
        body = ScheduleEntry
    ))
)]
pub async fn put_schedule(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<PutScheduleRequest>,
) -> ApiResult<Json<ScheduleEntry>> {
    Ok(Json(
        dispatch(
            &state,
            SCHEDULE_V1,
            schedule_actions::SAVE,
            params_of(&request.into_save(id))?,
        )
        .await?,
    ))
}

/// `DELETE /v1/schedules/{id}`: remove one schedule.
#[utoipa::path(
    delete,
    path = "/v1/schedules/{id}",
    tag = "resources",
    operation_id = "delete_schedule",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "The schedule is gone"))
)]
pub async fn delete_schedule(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    run(
        &state,
        SCHEDULE_V1,
        schedule_actions::DELETE,
        params_of(&ScheduleDeleteRequest { id })?,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/audit`: page through the audit log.
#[utoipa::path(
    get,
    path = "/v1/audit",
    tag = "resources",
    operation_id = "list_audit",
    security(("bearer_auth" = [])),
    params(AuditListRequest),
    extensions(("x-ene-query-schema" = json!("AuditListRequest"))),
    responses((
        status = 200,
        description = "One page of audited tool calls, newest first",
        body = AuditListResponse
    ))
)]
pub async fn list_audit(
    State(state): State<Arc<HostState>>,
    ApiQuery(request): ApiQuery<AuditListRequest>,
) -> ApiResult<Json<AuditListResponse>> {
    Ok(Json(
        dispatch(&state, AUDIT_V1, audit_actions::LIST, params_of(&request)?).await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_that_leaves_a_field_out_blames_that_field() {
        assert_eq!(
            blamed_field("missing field `base_revision` at line 1 column 26"),
            Some("base_revision")
        );
        assert_eq!(
            blamed_field("unknown field `revision`, expected one of `base_revision`"),
            Some("revision")
        );
        assert_eq!(
            blamed_field("invalid type: integer `9`, expected a string at line 1 column 18"),
            None
        );
    }

    #[test]
    fn a_body_that_will_not_deserialize_is_refused_typed() {
        let refusal = blamed("missing field `base_revision`".to_owned());
        assert_eq!(
            refusal.payload.field.as_deref(),
            Some("base_revision"),
            "the field is named"
        );
        assert_eq!(refusal.status, StatusCode::BAD_REQUEST);
        let unnamed = blamed("expected value at line 1 column 1".to_owned());
        assert_eq!(unnamed.payload.field.as_deref(), Some("body"));
    }
}
