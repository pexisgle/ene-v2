//! The paired-device and node routes: `/v1/clients*` lists and revokes the
//! devices paired with this host, and `/v1/nodes*` lists the paired nodes and
//! pauses or resumes them.
//!
//! Both sit behind the `presence` role (`docs/api.md` section 5): revoking a
//! device closes its open Control WS at once, so a token cannot outlive the
//! revocation on a connection that is already open.

use crate::server::error::ApiResult;
use crate::server::state::{Area, HostState};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use ene_domain::id::ClientId;
use ene_protocol::http::SetNodeEnabledRequest;
use std::sync::Arc;

/// `GET /v1/clients`: every paired device.
pub async fn list_clients(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(serde_json::json!({
        "clients": state.auth.list_clients().await?,
    })))
}

/// `DELETE /v1/clients/{client_id}`: revoke a device's token. Revoking an
/// unknown device is not an error.
///
/// A revoked device loses its open socket at once: its Control WS is closed
/// here, so the token cannot outlive the revocation on a connection that is
/// already open.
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
pub async fn list_nodes(State(state): State<Arc<HostState>>) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(serde_json::json!({
        "nodes": state.nodes().await?,
    })))
}

/// `PUT /v1/nodes/{client_id}`: pause or resume one node.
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
