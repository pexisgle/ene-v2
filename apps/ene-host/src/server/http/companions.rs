//! The companion routes: `/v1/companions*` creates, replaces, deletes, calls
//! and dismisses a companion (`docs/api.md` 3-2, コンパニオンの居場所).
//!
//! Every route sits behind the `presence` role. Calling and dismissing act with
//! this device's own authority: the companion moves onto, or rests away from,
//! the device its token is bound to.

use crate::server::auth::AuthPrincipal;
use crate::server::error::ApiResult;
use crate::server::state::{Area, HostState};
use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::CompanionId;
use ene_protocol::http::{DeleteCompanionQuery, PutCompanionRequest};
use ene_store::companions::NewCompanion;
use std::sync::Arc;

/// `PUT /v1/companions/{id}`: create or replace a companion.
#[utoipa::path(
    put,
    path = "/v1/companions/{companion_id}",
    tag = "companions",
    operation_id = "put_companion",
    security(("bearer_auth" = [])),
    request_body = PutCompanionRequest,
    responses((status = 204, description = "The companion is created or replaced"))
)]
pub async fn put_companion(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<String>,
    Json(request): Json<PutCompanionRequest>,
) -> ApiResult<StatusCode> {
    let companion = NewCompanion {
        id: CompanionId::from(companion_id),
        avatar_sha256: request.avatar_sha256,
        profile: request.profile,
    };
    state
        .kernel
        .put_companion(companion, request.revision)
        .await?;
    state.announce(Area::Companions).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/companions/{id}`: delete a companion and, with
/// `?shared_messages=delete`, its words in the companions that shared the
/// conversation.
#[utoipa::path(
    delete,
    path = "/v1/companions/{companion_id}",
    tag = "companions",
    operation_id = "delete_companion",
    security(("bearer_auth" = [])),
    extensions(("x-ene-query-schema" = json!("DeleteCompanionQuery"))),
    responses((status = 204, description = "The companion is gone"))
)]
pub async fn delete_companion(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<String>,
    Query(query): Query<DeleteCompanionQuery>,
) -> ApiResult<StatusCode> {
    let companion_id = CompanionId::from(companion_id);
    // A plugin that did not confirm is reported, but the companion is gone
    // either way, so the others are told before the answer goes out.
    let deleted = state
        .kernel
        .delete_companion(&companion_id, query.deletes_shared())
        .await;
    state.announce(Area::Companions).await;
    deleted?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/companions/{id}/call`: move a companion onto this device, which is
/// the one its token is bound to (`docs/api.md` 3-2, コンパニオンの居場所).
#[utoipa::path(
    post,
    path = "/v1/companions/{companion_id}/call",
    tag = "companions",
    operation_id = "call_companion",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "The companion is on this device"))
)]
pub async fn call_companion(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(companion_id): Path<String>,
) -> ApiResult<StatusCode> {
    state
        .kernel
        .call_companion(&principal.client_id, &CompanionId::from(companion_id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/companions/{id}/dismiss`: put a companion of this device to rest
/// until it is called again.
#[utoipa::path(
    post,
    path = "/v1/companions/{companion_id}/dismiss",
    tag = "companions",
    operation_id = "dismiss_companion",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "The companion rests"))
)]
pub async fn dismiss_companion(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(companion_id): Path<String>,
) -> ApiResult<StatusCode> {
    state
        .kernel
        .dismiss_companion(&principal.client_id, &CompanionId::from(companion_id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
