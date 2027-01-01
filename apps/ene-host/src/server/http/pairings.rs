//! The pairing invite routes: `docs/api.md` sections 2-1 and 5.
//!
//! Issuing an invite and listing or cancelling them sit behind the `presence`
//! role, while redeeming is deliberately unauthenticated — the redeeming
//! device has no token yet and proves itself with the one-time code. Device
//! and node management lives in [`super::clients`].

use crate::server::error::ApiResult;
use crate::server::state::HostState;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use ene_protocol::http::{
    CreatePairingRequest, CreatePairingResponse, PairingListResponse, RedeemPairingRequest,
    RedeemPairingResponse,
};
use std::sync::Arc;

/// `POST /v1/pairings`: a paired presence issues a one-time invite code. The
/// code is answered exactly once, here.
#[utoipa::path(
    post,
    path = "/v1/pairings",
    tag = "pairings",
    operation_id = "create_pairing",
    security(("bearer_auth" = [])),
    request_body = CreatePairingRequest,
    responses((
        status = 200,
        description = "The invite, its one-time code and its expiry",
        body = CreatePairingResponse
    ))
)]
pub async fn create_pairing(
    State(state): State<Arc<HostState>>,
    Json(request): Json<CreatePairingRequest>,
) -> ApiResult<Json<CreatePairingResponse>> {
    Ok(Json(state.auth.create_pairing(&request)?))
}

/// `POST /v1/pairings/redeem`: a new device exchanges the one-time code for a
/// bearer token bound to its `client_id`. The call consumes the code.
#[utoipa::path(
    post,
    path = "/v1/pairings/redeem",
    tag = "pairings",
    operation_id = "redeem_pairing",
    request_body = RedeemPairingRequest,
    responses((
        status = 200,
        description = "The device's token and the roles it grants",
        body = RedeemPairingResponse
    ))
)]
pub async fn redeem_pairing(
    State(state): State<Arc<HostState>>,
    Json(request): Json<RedeemPairingRequest>,
) -> ApiResult<Json<RedeemPairingResponse>> {
    Ok(Json(state.auth.redeem_pairing(&request).await?))
}

/// `GET /v1/pairings`: list the invites still waiting to be redeemed, without
/// their one-time codes.
#[utoipa::path(
    get,
    path = "/v1/pairings",
    tag = "pairings",
    operation_id = "list_pairings",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "Every invite still waiting to be redeemed",
        body = PairingListResponse
    ))
)]
pub async fn list_pairings(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<PairingListResponse>> {
    Ok(Json(PairingListResponse {
        pairings: state.auth.list_pairings(),
    }))
}

/// `DELETE /v1/pairings/{id}`: cancel a waiting invite. Cancelling one that is
/// already gone is not an error. The route sits behind `require_presence`, so
/// only a paired presence device reaches it.
#[utoipa::path(
    delete,
    path = "/v1/pairings/{pairing_id}",
    tag = "pairings",
    operation_id = "cancel_pairing",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "The invite is gone"))
)]
pub async fn cancel_pairing(
    State(state): State<Arc<HostState>>,
    Path(pairing_id): Path<String>,
) -> ApiResult<StatusCode> {
    state.auth.cancel_pairing(&pairing_id);
    Ok(StatusCode::NO_CONTENT)
}
