//! The host settings and backup routes: `/v1/settings/host` reads and saves the
//! host-wide settings, and `/v1/backup` writes one consistent copy of the whole
//! database (`docs/api.md` section 5).
//!
//! Every write here is optimistic (`revision`, with `0` creating) and answers
//! `409 changed_elsewhere` when the row moved. Provider connections, model
//! assignments, usage and plugin configuration live in [`super::providers`]
//! and [`super::plugins`].

use crate::server::auth::AuthPrincipal;
use crate::server::error::{ApiError, ApiResult};
use crate::server::state::{Area, HostState};
use axum::{Extension, Json, extract::State, http::StatusCode};
use ene_protocol::http::{BackupRequest, BackupResponse, HostSettingsView, PutHostSettingsRequest};
use std::sync::Arc;

/// `GET /v1/settings/host`: the host-wide settings, with the revision a save
/// must base on.
#[utoipa::path(
    get,
    path = "/v1/settings/host",
    tag = "settings",
    operation_id = "host_settings",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "The host-wide settings and the revision a save must base on",
        body = HostSettingsView
    ))
)]
pub async fn get_host_settings(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<HostSettingsView>> {
    Ok(Json(state.kernel.host_settings()))
}

/// `PUT /v1/settings/host`: save the host-wide settings.
///
/// An unknown IANA timezone is `400 invalid_input` naming `timezone`, and a
/// stale `revision` is `409 changed_elsewhere`; the kernel decides both and the
/// types carry them here unchanged.
#[utoipa::path(
    put,
    path = "/v1/settings/host",
    tag = "settings",
    operation_id = "put_host_settings",
    security(("bearer_auth" = [])),
    request_body = PutHostSettingsRequest,
    responses((status = 204, description = "The settings took the new value"))
)]
pub async fn put_host_settings(
    State(state): State<Arc<HostState>>,
    Json(request): Json<PutHostSettingsRequest>,
) -> ApiResult<StatusCode> {
    state.kernel.put_host_settings(request).await?;
    state.announce(Area::Settings).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/backup`: write one consistent copy of the whole database to
/// `path` while the host keeps serving.
///
/// This route touches the person's file system, so it is the one call a paired
/// device may not make: a `presence` token on a phone is enough to talk to the
/// companion, not to read this machine's disk.
#[utoipa::path(
    post,
    path = "/v1/backup",
    tag = "settings",
    operation_id = "backup",
    security(("bearer_auth" = [])),
    request_body = BackupRequest,
    responses((
        status = 200,
        description = "Where the snapshot was written and how many bytes it holds",
        body = BackupResponse
    ))
)]
pub async fn backup(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(request): Json<BackupRequest>,
) -> ApiResult<Json<BackupResponse>> {
    if !state.is_local(&principal) {
        return Err(ApiError::forbidden(
            "backup requires local host authorization",
        ));
    }
    let path = request.path.trim();
    if path.is_empty() {
        return Err(ApiError::invalid("path", "a backup path is required"));
    }
    let bytes = state
        .kernel
        .backup_database(std::path::Path::new(path))
        .await?;
    Ok(Json(BackupResponse {
        path: path.to_owned(),
        bytes,
    }))
}
