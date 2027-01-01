//! The provider routes: `/v1/connections*` saves and probes model provider
//! connections, `/v1/models/assignments` replaces the model assignments,
//! `/v1/providers/{id}/models` lists a connection's catalogue, and `/v1/usage`
//! reports the summed usage rows (`docs/api.md` section 5).
//!
//! Every write here is optimistic (`revision`, with `0` creating) and answers
//! `409 changed_elsewhere` when the row moved; every view leaves a secret out —
//! a connection's API key moves to the secret store and never into the record.

use crate::server::error::{ApiError, ApiResult};
use crate::server::state::{Area, HostState};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::{ConnectionId, PluginId};
use ene_host_kernel::models::{StoredConnection, StoredModelAssignment};
use ene_protocol::control::ConnectionCheckView;
use ene_protocol::http::{
    ProviderModelsResponse, PutConnectionRequest, PutModelAssignmentsRequest, UsageCost,
    UsageCostKind, UsageQuery, UsageResponse, UsageRowView,
};
use jiff::Timestamp;
use std::sync::Arc;

/// `PUT /v1/connections/{id}`: save a connection and its key in one request.
/// The key moves to the secret store and never into the record.
///
/// A request without `api_key`, or with the `null` a view shows, leaves the
/// saved key alone; an empty one removes it.
#[utoipa::path(
    put,
    path = "/v1/connections/{connection_id}",
    tag = "providers",
    operation_id = "put_connection",
    security(("bearer_auth" = [])),
    request_body = PutConnectionRequest,
    responses((status = 204, description = "The connection and its key are saved"))
)]
pub async fn put_connection(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<String>,
    Json(request): Json<PutConnectionRequest>,
) -> ApiResult<StatusCode> {
    if request.display_name.trim().is_empty() {
        return Err(ApiError::invalid("display_name", "a name is required"));
    }
    let mut settings = request.settings;
    let adapter = settings
        .remove("adapter")
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| adapter_of(&state, &request.provider));
    let secret = match settings.remove("api_key") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(key)) => Some(key.trim().to_owned()),
        Some(_) => return Err(ApiError::invalid("api_key", "must be a string")),
    };
    let endpoint = settings
        .get("endpoint")
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let connection_id = ConnectionId::from(connection_id);
    // The kernel keeps the slot the saved key lives under when this request
    // carries none, and drops it when the key is emptied.
    let secret_slot = secret.is_some().then(|| secret_slot_of(&connection_id));
    let mut connection = StoredConnection {
        id: connection_id,
        adapter,
        label: request.display_name.trim().to_owned(),
        endpoint,
        secret_slot,
        settings: settings.into_iter().collect(),
        is_local: false,
    };
    connection.is_local = ene_host_kernel::models::is_local_connection(&connection);
    state
        .kernel
        .put_connection(connection, secret.as_deref(), request.revision)
        .await?;
    state.announce(Area::Settings).await;
    Ok(StatusCode::NO_CONTENT)
}

/// The secret-store account a connection's API key lives under.
fn secret_slot_of(connection_id: &ConnectionId) -> String {
    format!("connection.{connection_id}.api_key")
}

/// `DELETE /v1/connections/{id}`: remove a connection and its secret.
#[utoipa::path(
    delete,
    path = "/v1/connections/{connection_id}",
    tag = "providers",
    operation_id = "delete_connection",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "The connection and its secret are gone"))
)]
pub async fn delete_connection(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<String>,
) -> ApiResult<StatusCode> {
    let connection_id = ConnectionId::from(connection_id);
    state.kernel.delete_connection(&connection_id).await?;
    state
        .store
        .delete_record(
            crate::server::state::KIND_CONNECTION_CHECK,
            connection_id.as_str(),
        )
        .await?;
    state.announce(Area::Settings).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/connections/{id}/probe`: ask a connection whether it answers, and
/// keep the result as its `last_checks` row.
#[utoipa::path(
    post,
    path = "/v1/connections/{connection_id}/probe",
    tag = "providers",
    operation_id = "probe_connection",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "Whether the connection answered, and when it was asked",
        body = ConnectionCheckView
    ))
)]
pub async fn probe_connection(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<String>,
) -> ApiResult<Json<ConnectionCheckView>> {
    let connection_id = ConnectionId::from(connection_id);
    let probed = state.kernel.probe_connection(&connection_id).await?;
    let check = ConnectionCheckView {
        connection_id,
        ok: probed.reachable,
        detail: probed.detail,
        checked_at: Timestamp::now().to_string(),
    };
    state.save_check(&check).await?;
    state.announce(Area::Settings).await;
    Ok(Json(check))
}

/// `PUT /v1/models/assignments`: replace every model assignment at once. Every
/// entry names the revision it was edited from, so a stale screen cannot undo
/// what another device saved; the kernel checks them all in one transaction.
#[utoipa::path(
    put,
    path = "/v1/models/assignments",
    tag = "providers",
    operation_id = "put_model_assignments",
    security(("bearer_auth" = [])),
    request_body = PutModelAssignmentsRequest,
    responses((status = 204, description = "Every assignment took the new value"))
)]
pub async fn put_model_assignments(
    State(state): State<Arc<HostState>>,
    Json(request): Json<PutModelAssignmentsRequest>,
) -> ApiResult<StatusCode> {
    // The route only ever names host-wide assignments, so a stored
    // per-companion override is kept by the kernel rather than deleted.
    let assignments = request
        .assignments
        .into_iter()
        .map(|entry| {
            (
                StoredModelAssignment {
                    slot: entry.slot,
                    companion_id: None,
                    connection_id: entry.connection_id,
                    model_id: entry.model,
                    settings: entry.settings.into_iter().collect(),
                },
                entry.revision,
            )
        })
        .collect();
    state.kernel.put_model_assignments(assignments).await?;
    state.announce(Area::Settings).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/usage`: the summed usage rows for a day range.
#[utoipa::path(
    get,
    path = "/v1/usage",
    tag = "providers",
    operation_id = "usage",
    security(("bearer_auth" = [])),
    extensions(("x-ene-query-schema" = json!("UsageQuery"))),
    responses((
        status = 200,
        description = "One row per day, purpose, companion, connection and model",
        body = UsageResponse
    ))
)]
pub async fn usage(
    State(state): State<Arc<HostState>>,
    Query(query): Query<UsageQuery>,
) -> ApiResult<Json<UsageResponse>> {
    let rows = state
        .kernel
        .query_usage(query.from.as_deref(), query.to.as_deref())
        .await?;
    Ok(Json(UsageResponse {
        rows: rows.into_iter().map(usage_row).collect(),
    }))
}

/// `GET /v1/providers/{connection_id}/models`: the models a connection offers.
#[utoipa::path(
    get,
    path = "/v1/providers/{connection_id}/models",
    tag = "providers",
    operation_id = "provider_models",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "The models this connection offers",
        body = ProviderModelsResponse
    ))
)]
pub async fn provider_models(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<String>,
) -> ApiResult<Json<ProviderModelsResponse>> {
    Ok(Json(ProviderModelsResponse {
        models: state
            .kernel
            .list_provider_models(&ConnectionId::from(connection_id))
            .await?,
    }))
}

/// The adapter a connection names: the plugin's own adapter when it declares
/// exactly one, the provider id itself when it names an adapter, and otherwise
/// the plugin id, which the settings screen shows as unknown.
fn adapter_of(state: &HostState, provider: &PluginId) -> String {
    for plugin in state.kernel.list_plugins() {
        let declared = &plugin.descriptor.providers;
        if declared.iter().any(|decl| decl.id == provider.as_str()) {
            return provider.as_str().to_owned();
        }
        if plugin.descriptor.id == *provider && declared.len() == 1 {
            return declared[0].id.clone();
        }
    }
    provider.as_str().to_owned()
}

/// One stored usage row as `GET /v1/usage` shows it.
fn usage_row(row: ene_store::usage::UsageRow) -> UsageRowView {
    let cost = row.cost_usd.map(|amount| UsageCost {
        amount,
        currency: "USD".to_owned(),
        kind: if row.cost_is_estimate {
            UsageCostKind::Estimate
        } else {
            UsageCostKind::Actual
        },
    });
    UsageRowView {
        date: row.day,
        purpose: row.slot,
        companion_id: Some(row.companion_id),
        connection_id: row.connection_id,
        model: row.model_id,
        modality: row.modality,
        input_units: row.input_tokens,
        cached_units: row.cached_input_tokens,
        output_units: row.output_tokens,
        unknown_calls: row.unknown_calls,
        cost,
    }
}
