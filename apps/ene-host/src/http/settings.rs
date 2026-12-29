#![forbid(unsafe_code)]

//! Settings routes: provider connections, model assignments, usage, provider
//! catalogues, plugin configuration and history erasure.
//!
//! Every write here is optimistic (`revision`, with `0` creating) and answers
//! `409 changed_elsewhere` when the row moved; every view leaves a secret out.

use super::{CompanionQuery, HistoryEraseRequest, PluginListResponse, ProviderModelsResponse};
use crate::auth::AuthPrincipal;
use crate::error::{ApiError, ApiResult};
use crate::state::{Area, HostState};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::{ConnectionId, PluginId};
use ene_host_kernel::models::{KIND_MODEL_ASSIGNMENT, StoredConnection, StoredModelAssignment};
use ene_host_kernel::{PluginConfig, plugins::KIND_PLUGIN_STATE};
use ene_protocol::control::ConnectionCheckView;
use ene_protocol::http::{
    BackupRequest, BackupResponse, HistoryEraseResponse, HostSettingsView, PluginActionRequest,
    PluginActionResponse, PutConnectionRequest, PutHostSettingsRequest, PutModelAssignmentsRequest,
    PutPluginRequest, UsageCost, UsageCostKind, UsageQuery, UsageResponse, UsageRowView,
};
use jiff::Timestamp;
use std::sync::Arc;

/// `PUT /v1/connections/{id}`: save a connection and its key in one request.
/// The key moves to the secret store and never into the record.
///
/// A request without `api_key`, or with the `null` a view shows, leaves the
/// saved key alone; an empty one removes it.
pub async fn put_connection(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<ConnectionId>,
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
pub async fn delete_connection(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<ConnectionId>,
) -> ApiResult<StatusCode> {
    state.kernel.delete_connection(&connection_id).await?;
    state
        .store
        .delete_record(KIND_CONNECTION_CHECK, connection_id.as_str())
        .await?;
    state.announce(Area::Settings).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/connections/{id}/probe`: ask a connection whether it answers, and
/// keep the result as its `last_checks` row.
pub async fn probe_connection(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<ConnectionId>,
) -> ApiResult<Json<ConnectionCheckView>> {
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
/// what another device saved.
pub async fn put_model_assignments(
    State(state): State<Arc<HostState>>,
    Json(request): Json<PutModelAssignmentsRequest>,
) -> ApiResult<StatusCode> {
    let mut assignments = Vec::with_capacity(request.assignments.len());
    for entry in request.assignments {
        let assignment = StoredModelAssignment {
            slot: entry.slot,
            companion_id: None,
            connection_id: entry.connection_id,
            model_id: entry.model,
            settings: entry.settings.into_iter().collect(),
        };
        let revision = state
            .store
            .get_record::<serde_json::Value>(KIND_MODEL_ASSIGNMENT, &assignment.key())
            .await?
            .map_or(0, |record| record.revision);
        if revision != entry.revision {
            return Err(ApiError::changed_elsewhere(format!(
                "the `{}` assignment is at revision {revision}, not {}",
                assignment.slot, entry.revision
            )));
        }
        assignments.push(assignment);
    }
    state.kernel.put_model_assignments(assignments).await?;
    state.announce(Area::Settings).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/usage`: the summed usage rows for a day range.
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
pub async fn provider_models(
    State(state): State<Arc<HostState>>,
    Path(connection_id): Path<ConnectionId>,
) -> ApiResult<Json<ProviderModelsResponse>> {
    Ok(Json(ProviderModelsResponse {
        models: state.kernel.list_provider_models(&connection_id).await?,
    }))
}

/// `GET /v1/plugins`: every plugin and the state the person gave it.
pub async fn list_plugins(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<PluginListResponse>> {
    Ok(Json(PluginListResponse {
        plugins: state.settings().await?.plugins,
    }))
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
    let stored = state
        .store
        .get_record::<serde_json::Value>(KIND_PLUGIN_STATE, plugin_id.as_str())
        .await?;
    let revision = stored.as_ref().map_or(0, |record| record.revision);
    if revision != request.revision {
        return Err(ApiError::changed_elsewhere(format!(
            "plugin {plugin_id} is based on revision {revision}, not {}",
            request.revision
        )));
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
    state.kernel.configure_plugin(&plugin_id, config).await?;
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

/// `POST /v1/history/erase`: physically erase conversation history while the
/// host keeps running, then broadcast `history.erased`.
pub async fn erase_history(
    State(state): State<Arc<HostState>>,
    Json(request): Json<HistoryEraseRequest>,
) -> ApiResult<Json<HistoryEraseResponse>> {
    state
        .kernel
        .erase_history(request.companion_id.as_ref())
        .await?;
    Ok(Json(HistoryEraseResponse {
        erased: true,
        failed_plugins: Vec::new(),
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

/// The `records` kind one connection check is kept under, re-exported so both
/// the settings frame and this route name one constant.
pub use crate::state::KIND_CONNECTION_CHECK;

/// The plugin that screens every tool call: turning it off is the person's own
/// decision on this device, never a paired screen's.
const APPROVAL_PLUGIN: &str = "ene.approval";

/// `GET /v1/settings/host`: the host-wide settings, with the revision a save
/// must base on.
pub async fn get_host_settings(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<HostSettingsView>> {
    Ok(Json(state.kernel.host_settings().await?))
}

/// `PUT /v1/settings/host`: save the host-wide settings.
///
/// An unknown IANA timezone is `400 invalid_input` naming `timezone`, and a
/// stale `revision` is `409 changed_elsewhere`; the kernel decides both and the
/// types carry them here unchanged.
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

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::id::CompanionId;

    #[test]
    fn a_usage_row_keeps_its_counters_and_its_cost_kind() {
        let row = ene_store::usage::UsageRow {
            day: "2026-01-01".to_owned(),
            slot: "language".to_owned(),
            companion_id: CompanionId::from("ene"),
            connection_id: ConnectionId::from("mock"),
            model_id: "mock-model".to_owned(),
            modality: ene_domain::types::Modality::Language,
            calls: 1,
            unknown_calls: 0,
            input_tokens: 21,
            cached_input_tokens: 5,
            output_tokens: 8,
            audio_seconds: 0.0,
            tts_characters: 0,
            cost_usd: Some(0.5),
            cost_is_estimate: true,
        };
        let view = usage_row(row);
        assert_eq!(view.purpose, "language");
        assert_eq!(view.input_units, 21);
        assert_eq!(view.cached_units, 5);
        assert_eq!(view.output_units, 8);
        assert_eq!(
            view.cost.map(|cost| cost.kind),
            Some(UsageCostKind::Estimate)
        );
    }

    #[test]
    fn a_cost_without_a_price_is_left_out() {
        let row = ene_store::usage::UsageRow {
            day: "2026-01-01".to_owned(),
            slot: "language".to_owned(),
            companion_id: CompanionId::from("ene"),
            connection_id: ConnectionId::from("mock"),
            model_id: "mock-model".to_owned(),
            modality: ene_domain::types::Modality::Language,
            calls: 1,
            unknown_calls: 1,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            audio_seconds: 0.0,
            tts_characters: 0,
            cost_usd: None,
            cost_is_estimate: false,
        };
        assert_eq!(usage_row(row).cost, None);
        assert_eq!(
            UsageCost {
                amount: 1.0,
                currency: "USD".to_owned(),
                kind: UsageCostKind::Actual
            }
            .currency,
            "USD"
        );
    }
}
