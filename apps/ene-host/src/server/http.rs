//! The `/v1/*` HTTP surface: one thin Axum router over the kernel, the token
//! store and the blob stores, per `docs/api.md` section 5.
//!
//! Every route is either public (`/v1/health`, the invite redemption of a
//! device that has no token yet), open to both roles (the short-lived blobs)
//! or `presence` only. The middlewares keep those tables in one place:
//! [`guard`] enforces the `Host` / `Origin` rules before anything else runs,
//! [`cors_layer`] answers preflights and echoes listed origins only,
//! [`trace_layer`] wraps everything in method/URI-only request spans, and
//! [`require_presence`] / [`require_any_role`] translate a missing or
//! insufficient token into the typed `ErrorResponse` the clients already
//! parse.

pub mod chat;
pub mod clients;
pub mod companions;
pub mod media;
pub mod pairings;
pub mod plugins;
pub mod providers;
pub mod resources;
pub mod settings;

use super::auth::middleware::{cors_layer, guard, require_any_role, require_presence, trace_layer};
use super::state::HostState;
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use ene_protocol::envelope::SUPPORTED_VERSIONS;
use ene_protocol::http::HealthResponse;
use std::sync::Arc;

/// The `?companion_id=` of `DELETE /v1/plugins/{id}/data` and the body of
/// `POST /v1/history/erase`: one companion's data, or every companion's when
/// absent.
#[derive(Debug, Default, serde::Deserialize)]
pub struct CompanionQuery {
    /// Erase only the data derived from this companion.
    #[serde(default)]
    pub companion_id: Option<ene_domain::id::CompanionId>,
}

/// The `?shared_messages=delete` switch of `DELETE /v1/companions/{id}`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SharedMessagesQuery {
    /// `delete` also erases the companion's words from its co-witnesses.
    #[serde(default)]
    pub shared_messages: Option<String>,
}

impl SharedMessagesQuery {
    /// Whether the companion's shared words go with it.
    pub fn deletes_shared(&self) -> bool {
        self.shared_messages.as_deref() == Some("delete")
    }
}

/// The whole `/v1/*` app.
pub fn router(state: Arc<HostState>) -> Router {
    let open = Router::new()
        .route("/v1/health", get(health))
        // Redemption is open: the device has no token yet and proves itself
        // with the one-time invite code.
        .route("/v1/pairings/redeem", post(pairings::redeem_pairing))
        // The socket authenticates itself: its upgrade header or its `hello`
        // carries the token, so it is not behind a role middleware.
        .route("/v1/ws/control", get(super::ws::control));

    let both_roles = Router::new()
        .route(
            "/v1/blobs",
            // Axum buffers a `Bytes` body up to 2 MiB by default, so the
            // route states the store's own bound; `BlobStore::put` still
            // refuses anything above it.
            post(media::upload_blob).layer(DefaultBodyLimit::max(crate::blobs::MAX_BLOB_BYTES)),
        )
        .route("/v1/blobs/{blob_id}", get(media::download_blob))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_any_role,
        ));

    let presence = presence_routes().route_layer(middleware::from_fn_with_state(
        state.clone(),
        require_presence,
    ));

    Router::new()
        .merge(open)
        .merge(both_roles)
        .merge(presence)
        .fallback(not_found)
        .layer(cors_layer(state.guard.allowed_origins()))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .layer(trace_layer())
        .with_state(state)
}

/// Every route only a paired `presence` device may reach.
fn presence_routes() -> Router<Arc<HostState>> {
    Router::new()
        .route(
            "/v1/pairings",
            get(pairings::list_pairings).post(pairings::create_pairing),
        )
        .route(
            "/v1/pairings/{pairing_id}",
            delete(pairings::cancel_pairing),
        )
        .route("/v1/clients", get(clients::list_clients))
        .route("/v1/clients/{client_id}", delete(clients::revoke_client))
        .route("/v1/nodes", get(clients::list_nodes))
        .route("/v1/nodes/{client_id}", put(clients::set_node_enabled))
        .route(
            "/v1/companions/{companion_id}",
            put(companions::put_companion).delete(companions::delete_companion),
        )
        .route(
            "/v1/companions/{companion_id}/call",
            post(companions::call_companion),
        )
        .route(
            "/v1/companions/{companion_id}/dismiss",
            post(companions::dismiss_companion),
        )
        .route(
            "/v1/avatars",
            // A VRM model is much larger than a JSON body, so the route states
            // the avatar store's own bound instead of Axum's 2 MiB default.
            put(media::put_avatar).layer(DefaultBodyLimit::max(crate::blobs::MAX_AVATAR_BYTES)),
        )
        .route("/v1/avatars/{sha256}", get(media::get_avatar))
        .route("/v1/chat/send", post(chat::send_chat))
        .route("/v1/stimuli", post(chat::send_stimulus))
        .route(
            "/v1/utterances/{utterance_id}/stop",
            post(chat::stop_utterance),
        )
        .route("/v1/turns/{turn_id}/stop", post(chat::stop_turn))
        .route("/v1/history", get(chat::history))
        .route("/v1/history/erase", post(chat::erase_history))
        .route(
            "/v1/connections/{connection_id}",
            put(providers::put_connection).delete(providers::delete_connection),
        )
        .route(
            "/v1/connections/{connection_id}/probe",
            post(providers::probe_connection),
        )
        .route(
            "/v1/models/assignments",
            put(providers::put_model_assignments),
        )
        .route("/v1/usage", get(providers::usage))
        .route(
            "/v1/providers/{connection_id}/models",
            get(providers::provider_models),
        )
        .route("/v1/plugins", get(plugins::list_plugins))
        .route("/v1/plugins/{plugin_id}", put(plugins::put_plugin))
        .route(
            "/v1/plugins/{plugin_id}/action",
            post(plugins::plugin_action),
        )
        .route(
            "/v1/plugins/{plugin_id}/data",
            delete(plugins::erase_plugin_data),
        )
        .route(
            "/v1/settings/host",
            get(settings::get_host_settings).put(settings::put_host_settings),
        )
        // The online snapshot and the approval-plugin switch act with this
        // device's own authority, which the handlers themselves check: a paired
        // phone is still a `presence`, so a role never decides it.
        .route("/v1/backup", post(settings::backup))
        // The typed standard resource routes: thin faces over whichever enabled
        // plugin declares the action set behind them (`docs/design/plugins.md`
        // 3-6).
        .route("/v1/memories", get(resources::list_memories))
        .route(
            "/v1/memories/{id}",
            put(resources::put_memory).delete(resources::delete_memory),
        )
        .route(
            "/v1/mind/{companion_id}",
            get(resources::get_mind).put(resources::put_mind),
        )
        .route("/v1/skills", get(resources::list_skills))
        .route(
            "/v1/skills/{name}",
            get(resources::get_skill)
                .put(resources::put_skill)
                .delete(resources::delete_skill),
        )
        .route("/v1/schedules", get(resources::list_schedules))
        .route(
            "/v1/schedules/{id}",
            put(resources::put_schedule).delete(resources::delete_schedule),
        )
        .route("/v1/audit", get(resources::list_audit))
}

/// `GET /v1/health`: the host is up and which protocol versions it speaks.
async fn health() -> impl IntoResponse {
    Json(HealthResponse {
        status: "ok".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        supported_versions: SUPPORTED_VERSIONS.to_vec(),
    })
}

/// The answer for a path this host does not serve: `GET /` is reserved for the
/// web client and is a `404` until it exists.
async fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}
