//! The `/v1/*` HTTP surface: one thin Axum router over the kernel, the token
//! store and the blob stores, per `docs/api.md` section 5.
//!
//! The routes and the document that publishes them are one tree. Every handler
//! states its own `#[utoipa::path]` and is mounted through
//! [`utoipa_axum::routes`], so [`api_router`] is both what a running host
//! serves and what `ene-host openapi` renders: a route cannot reach one and miss
//! the other.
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
use super::error::ApiError;
use super::openapi::ApiDoc;
use super::state::HostState;
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodRouter, get},
};
use ene_protocol::envelope::SUPPORTED_VERSIONS;
use ene_protocol::http::HealthResponse;
use std::sync::Arc;
use utoipa::OpenApi as _;
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt as _};
use utoipa_axum::routes;

/// The Control WS path: it carries no HTTP operation of its own (the AsyncAPI
/// document describes it), but the socket and that document name one address.
pub const CONTROL_WS_PATH: &str = "/v1/ws/control";

/// The whole `/v1/*` app, ready to listen.
pub fn router(state: Arc<HostState>) -> Router {
    let (routes, mut published) = api_router(Some(&state)).split_for_parts();
    // Rendered once, here: the document is a property of this build, not of the
    // request that asks for it, and it is tidied exactly as `ene-host openapi`
    // tidies the one it writes.
    super::openapi::tidy(&mut published);
    let document = match super::openapi::json_of(&published) {
        Ok(json) => Ok(json),
        Err(error) => Err(error.to_string()),
    };
    routes
        // Mounted on the finished router rather than the [`OpenApiRouter`], so
        // the document does not describe itself and a generated client spends
        // no method on the meta-spec.
        .route("/v1/openapi.json", openapi_route(document))
        .fallback(not_found)
        .layer(cors_layer(state.guard.allowed_origins()))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .layer(trace_layer())
        .with_state(state)
}

/// The routes and the OpenAPI operations they publish, in one tree.
///
/// `state` is only what the role middlewares need. `None` leaves them out and
/// builds the same tree, which is how the document is rendered with no host, no
/// store and no state folder behind it.
pub fn api_router(state: Option<&Arc<HostState>>) -> OpenApiRouter<Arc<HostState>> {
    let open = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health))
        // Redemption is open: the device has no token yet and proves itself
        // with the one-time invite code.
        .routes(routes!(pairings::redeem_pairing))
        // The socket authenticates itself: its upgrade header or its `hello`
        // carries the token, so it is not behind a role middleware.
        .route(CONTROL_WS_PATH, get(super::ws::control));

    let both_roles = OpenApiRouter::default()
        // Axum buffers a `Bytes` body up to 2 MiB by default, so the route
        // states the store's own bound; `BlobStore::put` still refuses anything
        // above it.
        .routes(
            routes!(media::upload_blob).layer(DefaultBodyLimit::max(super::blobs::MAX_BLOB_BYTES)),
        )
        .routes(routes!(media::download_blob));

    open.merge(with_any_role(both_roles, state))
        .merge(with_presence(presence_routes(), state))
        .fallback(not_found)
}

/// Every route only a paired `presence` device may reach.
fn presence_routes() -> OpenApiRouter<Arc<HostState>> {
    device_routes()
        .merge(companion_routes())
        .merge(dialogue_routes())
        .merge(provider_routes())
        .merge(plugin_routes())
        .merge(memory_routes())
        .merge(catalogue_routes())
}

/// `/v1/pairings*`, `/v1/clients*` and `/v1/nodes*`: who is paired with this
/// host.
fn device_routes() -> OpenApiRouter<Arc<HostState>> {
    OpenApiRouter::default()
        .routes(routes!(pairings::list_pairings, pairings::create_pairing))
        .routes(routes!(pairings::cancel_pairing))
        .routes(routes!(clients::list_clients))
        .routes(routes!(clients::revoke_client))
        .routes(routes!(clients::list_nodes))
        .routes(routes!(clients::set_node_enabled))
}

/// `/v1/companions*` and the avatar models they are drawn with.
fn companion_routes() -> OpenApiRouter<Arc<HostState>> {
    OpenApiRouter::default()
        .routes(routes!(
            companions::put_companion,
            companions::delete_companion
        ))
        .routes(routes!(companions::call_companion))
        .routes(routes!(companions::dismiss_companion))
        // A VRM model is much larger than a JSON body, so the route states the
        // avatar store's own bound instead of Axum's 2 MiB default.
        .routes(
            routes!(media::put_avatar).layer(DefaultBodyLimit::max(super::blobs::MAX_AVATAR_BYTES)),
        )
        .routes(routes!(media::get_avatar))
}

/// The dialogue: sentences, stimuli, turns and history.
fn dialogue_routes() -> OpenApiRouter<Arc<HostState>> {
    OpenApiRouter::default()
        .routes(routes!(chat::send_chat))
        .routes(routes!(chat::send_stimulus))
        .routes(routes!(chat::stop_utterance))
        .routes(routes!(chat::stop_turn))
        .routes(routes!(chat::history))
        .routes(routes!(chat::erase_history))
}

/// Provider connections, model assignments and usage.
fn provider_routes() -> OpenApiRouter<Arc<HostState>> {
    OpenApiRouter::default()
        .routes(routes!(
            providers::put_connection,
            providers::delete_connection
        ))
        .routes(routes!(providers::probe_connection))
        .routes(routes!(providers::put_model_assignments))
        .routes(routes!(providers::usage))
        .routes(routes!(providers::provider_models))
}

/// The plugins, the host settings and the online backup.
///
/// The online snapshot and the approval-plugin switch act with this device's
/// own authority, which the handlers themselves check: a paired phone is still a
/// `presence`, so a role never decides it.
fn plugin_routes() -> OpenApiRouter<Arc<HostState>> {
    OpenApiRouter::default()
        .routes(routes!(plugins::list_plugins))
        .routes(routes!(plugins::put_plugin))
        .routes(routes!(plugins::plugin_action))
        .routes(routes!(plugins::erase_plugin_data))
        .routes(routes!(
            settings::get_host_settings,
            settings::put_host_settings
        ))
        .routes(routes!(settings::backup))
}

/// The typed standard memory and mind routes: thin faces over whichever enabled
/// plugin declares the action set behind them (`docs/design/plugins.md` 3-6).
fn memory_routes() -> OpenApiRouter<Arc<HostState>> {
    OpenApiRouter::default()
        .routes(routes!(resources::list_memories))
        .routes(routes!(resources::put_memory, resources::delete_memory))
        .routes(routes!(resources::get_mind, resources::put_mind))
}

/// The typed standard skill, schedule and audit routes.
fn catalogue_routes() -> OpenApiRouter<Arc<HostState>> {
    OpenApiRouter::default()
        .routes(routes!(resources::list_skills))
        .routes(routes!(
            resources::get_skill,
            resources::put_skill,
            resources::delete_skill
        ))
        .routes(routes!(resources::list_schedules))
        .routes(routes!(resources::put_schedule, resources::delete_schedule))
        .routes(routes!(resources::list_audit))
}

/// The routes a token of any role reaches, behind [`require_any_role`].
fn with_any_role(
    router: OpenApiRouter<Arc<HostState>>,
    state: Option<&Arc<HostState>>,
) -> OpenApiRouter<Arc<HostState>> {
    match state {
        Some(state) => router.route_layer(middleware::from_fn_with_state(
            Arc::clone(state),
            require_any_role,
        )),
        None => router,
    }
}

/// The `presence` routes, behind [`require_presence`].
fn with_presence(
    router: OpenApiRouter<Arc<HostState>>,
    state: Option<&Arc<HostState>>,
) -> OpenApiRouter<Arc<HostState>> {
    match state {
        Some(state) => router.route_layer(middleware::from_fn_with_state(
            Arc::clone(state),
            require_presence,
        )),
        None => router,
    }
}

/// `GET /v1/openapi.json`: the document `ene-host openapi` writes.
///
/// The answer is the one rendered when this router was built; a document that
/// could not be rendered (which a tree utoipa built cannot make happen) is
/// still refused in the typed shape.
fn openapi_route(document: Result<String, String>) -> MethodRouter<Arc<HostState>> {
    get(move || {
        let answer = match &document {
            Ok(json) => (
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )],
                json.clone(),
            )
                .into_response(),
            Err(reason) => ApiError::internal(reason.clone()).into_response(),
        };
        async move { answer }
    })
}

/// `GET /v1/health`: the host is up and which protocol versions it speaks.
#[utoipa::path(
    get,
    path = "/v1/health",
    tag = "system",
    operation_id = "health",
    responses((
        status = 200,
        description = "The host is up and these are the protocol versions it speaks",
        body = HealthResponse
    ))
)]
pub async fn health() -> Json<HealthResponse> {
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
