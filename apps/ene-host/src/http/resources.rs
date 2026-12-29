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

use crate::error::ApiResult;
use crate::state::HostState;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use ene_plugin_abi::actions::{
    AUDIT_V1, MEMORY_V1, SCHEDULE_V1, SKILL_V1, audit_actions, memory_actions, schedule_actions,
    skill_actions,
};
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

/// A query string as the params object a plugin action reads.
fn query_value(query: BTreeMap<String, String>) -> Value {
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
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    dispatch(&state, MEMORY_V1, memory_actions::LIST, query_value(query)).await
}

/// `PUT /v1/memories/{id}`: edit one memory or premise memo.
pub async fn put_memory(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        MEMORY_V1,
        memory_actions::UPDATE,
        serde_json::json!({ "id": id, "body": body }),
    )
    .await
}

/// `DELETE /v1/memories/{id}`: forget one memory or premise memo.
pub async fn delete_memory(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    dispatch(
        &state,
        MEMORY_V1,
        memory_actions::DELETE,
        serde_json::json!({ "id": id }),
    )
    .await
    .map(|_| StatusCode::NO_CONTENT)
}

/// `GET /v1/mind/{companion_id}`: the companion's current `Mind`.
pub async fn get_mind(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<String>,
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
pub async fn put_mind(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        MEMORY_V1,
        memory_actions::MIND_UPDATE,
        serde_json::json!({ "companion_id": companion_id, "body": body }),
    )
    .await
}

/// `GET /v1/skills`: every saved `SKILL.md` document.
pub async fn list_skills(
    State(state): State<Arc<HostState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    dispatch(&state, SKILL_V1, skill_actions::LIST, query_value(query)).await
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
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        SKILL_V1,
        skill_actions::SAVE,
        serde_json::json!({ "name": name, "body": body }),
    )
    .await
}

/// `DELETE /v1/skills/{name}`: remove one `SKILL.md` document.
pub async fn delete_skill(
    State(state): State<Arc<HostState>>,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    dispatch(
        &state,
        SKILL_V1,
        skill_actions::DELETE,
        serde_json::json!({ "name": name }),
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
        query_value(query),
    )
    .await
}

/// `PUT /v1/schedules/{id}`: create or overwrite one schedule.
pub async fn put_schedule(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    dispatch(
        &state,
        SCHEDULE_V1,
        schedule_actions::SAVE,
        serde_json::json!({ "id": id, "body": body }),
    )
    .await
}

/// `DELETE /v1/schedules/{id}`: remove one schedule.
pub async fn delete_schedule(
    State(state): State<Arc<HostState>>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    dispatch(
        &state,
        SCHEDULE_V1,
        schedule_actions::DELETE,
        serde_json::json!({ "id": id }),
    )
    .await
    .map(|_| StatusCode::NO_CONTENT)
}

/// `GET /v1/audit`: page through the audit log.
pub async fn list_audit(
    State(state): State<Arc<HostState>>,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Json<Value>> {
    dispatch(&state, AUDIT_V1, audit_actions::LIST, query_value(query)).await
}
