#![forbid(unsafe_code)]

//! Pairing, device and node routes: `docs/api.md` sections 2-1 and 5.
//!
//! Applying and polling are deliberately unauthenticated — the polling device
//! has no token yet and proves itself with the claim secret — while approving
//! and cancelling sit behind the `presence` role, as does revoking a device or
//! pausing a node.

use super::{ClientListResponse, NodeListResponse, pairing_secret};
use crate::error::ApiResult;
use crate::state::{Area, HostState};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use ene_domain::id::ClientId;
use ene_protocol::http::{
    CreatePairingRequest, CreatePairingResponse, PairingListResponse, PairingPollResponse,
    PairingStatus, PairingSummary, SetNodeEnabledRequest,
};
use std::sync::Arc;

/// `POST /v1/pairings`: a device asks for a token bound to its `client_id`.
pub async fn create_pairing(
    State(state): State<Arc<HostState>>,
    Json(request): Json<CreatePairingRequest>,
) -> ApiResult<Json<CreatePairingResponse>> {
    Ok(Json(state.auth.create_pairing(&request).await?))
}

/// `GET /v1/pairings/{id}`: poll an application with its claim secret. The
/// token comes back exactly once.
pub async fn poll_pairing(
    State(state): State<Arc<HostState>>,
    Path(pairing_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<PairingPollResponse>> {
    let secret = pairing_secret(&headers)?;
    Ok(Json(state.auth.poll_pairing(&pairing_id, &secret).await?))
}

/// `GET /v1/pairings`: list active pairing applications with their locally
/// derived SAS verification codes so a presence screen can approve them.
pub async fn list_pairings(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<PairingListResponse>> {
    let now = jiff::Timestamp::now();
    let mut pairings = Vec::new();
    for (pairing_id, record) in state.auth.pairings().await? {
        let active = matches!(
            record.status,
            PairingStatus::Pending | PairingStatus::Approved
        );
        let expired = record
            .expires_at
            .parse::<jiff::Timestamp>()
            .is_ok_and(|expires_at| expires_at <= now);
        if !active || expired {
            continue;
        }
        let sas_code = record.sas_code(&pairing_id);
        pairings.push(PairingSummary {
            pairing_id,
            client_id: record.client_id,
            label: record.label,
            roles: record.roles,
            sas_code,
            status: record.status,
            created_at: record.created_at,
            expires_at: record.expires_at,
        });
    }
    Ok(Json(PairingListResponse { pairings }))
}

/// `POST /v1/pairings/{id}/approve`: the person approves on a paired presence.
///
/// The code the person compared is logged, so a headless host's operator can
/// confirm which application was approved.
pub async fn approve_pairing(
    State(state): State<Arc<HostState>>,
    Path(pairing_id): Path<String>,
) -> ApiResult<StatusCode> {
    match state.auth.pairing_code(&pairing_id).await {
        Ok(code) => tracing::info!(pairing = %pairing_id, code = %code, "approving a pairing"),
        Err(error) => return Err(error),
    }
    state.auth.approve_pairing(&pairing_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/pairings/{id}`: cancel a waiting application. Cancelling one
/// that is already gone is not an error.
pub async fn cancel_pairing(
    State(state): State<Arc<HostState>>,
    Path(pairing_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    super::presence_of(&state, &headers).await?;
    state.auth.cancel_pairing(&pairing_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/clients`: every paired device.
pub async fn list_clients(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<ClientListResponse>> {
    Ok(Json(ClientListResponse {
        clients: state.auth.list_clients().await?,
    }))
}

/// `DELETE /v1/clients/{client_id}`: revoke a device's token. Revoking an
/// unknown device is not an error.
///
/// A revoked device loses its open sockets at once: its Control WS is closed
/// here and its Voice WS follows, so the token cannot outlive the revocation
/// on a connection that is already open.
pub async fn revoke_client(
    State(state): State<Arc<HostState>>,
    Path(client_id): Path<ClientId>,
) -> ApiResult<StatusCode> {
    state.auth.revoke_client(&client_id).await?;
    // The registry and the kernel move together under one lock, as they do when
    // a session opens or closes, so the two never disagree about the device.
    {
        let _ordered = state.sessions.lock().await;
        state.connections.close(&client_id);
        if let Err(error) = state.kernel.disconnect_client(&client_id).await {
            tracing::debug!(%error, client = %client_id, "the revoked device was already gone");
        }
    }
    state.announce(Area::Nodes).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/nodes`: every paired node and whether it may take calls.
pub async fn list_nodes(State(state): State<Arc<HostState>>) -> ApiResult<Json<NodeListResponse>> {
    Ok(Json(NodeListResponse {
        nodes: state.nodes().await?,
    }))
}

/// `PUT /v1/nodes/{client_id}`: pause or resume a node's tool publication.
pub async fn set_node_enabled(
    State(state): State<Arc<HostState>>,
    Path(client_id): Path<ClientId>,
    Json(request): Json<SetNodeEnabledRequest>,
) -> ApiResult<StatusCode> {
    state
        .auth
        .set_node_enabled(&client_id, request.enabled, request.revision)
        .await?;
    state.announce(Area::Nodes).await;
    Ok(StatusCode::NO_CONTENT)
}
