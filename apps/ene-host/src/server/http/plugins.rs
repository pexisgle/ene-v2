//! The plugin routes: `/v1/plugins*` lists every plugin, saves its enabled
//! state and settings, invokes its actions and erases its stored data
//! (`docs/api.md` section 5, [plugins](docs/design/plugins.md)).
//!
//! Every write here is optimistic (`revision`, with `0` creating) and answers
//! `409 changed_elsewhere` when the row moved. A plugin is never turned off on
//! the person's behalf: these bodies are only what they explicitly saved.

use super::CompanionQuery;
use crate::server::auth::AuthPrincipal;
use crate::server::error::{ApiError, ApiResult};
use crate::server::state::{Area, HostState};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::PluginId;
use ene_host_kernel::PluginConfig;
use ene_protocol::http::{PluginActionRequest, PluginActionResponse, PutPluginRequest};
use std::sync::Arc;

/// The plugin that screens every tool call: turning it off is the person's own
/// decision on this device, never a paired screen's.
const APPROVAL_PLUGIN: &str = "ene.approval";

/// `GET /v1/plugins`: every plugin and the state the person gave it.
pub async fn list_plugins(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(serde_json::json!({
        "plugins": state.settings().await?.plugins,
    })))
}

/// `PUT /v1/plugins/{id}`: enable or disable a plugin and save its settings.
///
/// A plugin is never turned off on the person's behalf: this body is only what
/// they explicitly saved. Turning `ene.approval` off takes this device's own
/// authority, because it is the guard every other call is screened by — the
/// check runs before the revision or the lookup, so a remote presence can
/// neither bypass it nor use it to probe which plugins exist.
pub async fn put_plugin(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(plugin_id): Path<PluginId>,
    Json(request): Json<PutPluginRequest>,
) -> ApiResult<StatusCode> {
    if plugin_id.as_str() == APPROVAL_PLUGIN && !request.enabled && !state.is_local(&principal) {
        return Err(ApiError::forbidden(
            "disabling ene.approval requires local host authorization",
        ));
    }
    let approved_tools = state
        .kernel
        .list_plugins()
        .into_iter()
        .find(|plugin| plugin.descriptor.id == plugin_id)
        .map(|plugin| plugin.approved_tools)
        .ok_or_else(|| ApiError::not_found(format!("plugin {plugin_id}")))?;
    let config = PluginConfig {
        settings: request.settings.into_iter().collect(),
        enabled: request.enabled,
        approved_tools,
    };
    state
        .kernel
        .configure_plugin(&plugin_id, config, Some(request.revision))
        .await?;
    state.announce(Area::Settings).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/plugins/{id}/action`: the generic pass-through to a plugin action.
pub async fn plugin_action(
    State(state): State<Arc<HostState>>,
    Path(plugin_id): Path<PluginId>,
    Json(request): Json<PluginActionRequest>,
) -> ApiResult<Json<PluginActionResponse>> {
    Ok(Json(PluginActionResponse {
        result: state
            .kernel
            .invoke_plugin_action(&plugin_id, &request.action, request.params)
            .await?,
    }))
}

/// `DELETE /v1/plugins/{id}/data`: erase what a plugin stored about the
/// conversation, keeping its settings. With `?companion_id=` only that
/// companion's data is announced.
pub async fn erase_plugin_data(
    State(state): State<Arc<HostState>>,
    Path(plugin_id): Path<PluginId>,
    Query(query): Query<CompanionQuery>,
) -> ApiResult<StatusCode> {
    state
        .kernel
        .erase_plugin_data(&plugin_id, query.companion_id.as_ref())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
