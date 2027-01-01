//! The two machine-readable documents of this host, both generated from the
//! code that serves them.
//!
//! [`ApiDoc`] is the OpenAPI 3.1 root: every `/v1/*` handler carries its
//! `#[utoipa::path]`, [`super::http::api_router`] mounts the same tree that
//! serves a running host, and [`openapi`] renders it, so a route cannot exist
//! without its document nor the document without its route. [`asyncapi`]
//! describes the Control WS in AsyncAPI 3.0 and copies its frame schemas out of
//! the OpenAPI document, so the two transports name one set of schemas.
//!
//! `ene-host openapi` and `ene-host asyncapi` print these documents, and
//! `schemas/openapi.json` / `schemas/asyncapi.json` are what they printed, so a
//! build that changes the surface fails `tests/openapi.rs` until the files are
//! regenerated.

use crate::server::http;
use ene_protocol::control::{
    ActiveTurnState, ChatMessagePayload, ClientControlFrame, ClientControlMessage,
    ClientUpdatePayload, CompanionState, ConnectionCheckView, ConnectionRecordView, ErrorPayload,
    HelloAuth, HelloPayload, MessageCause, MessageInput, ModelAssignmentEntry, NodeCaps, NodeState,
    PluginSettingsView, PresenceCaps, PresenceState, ReplyPayload, ServerControlFrame,
    ServerControlMessage, StateSettingsPayload, StateSnapshotPayload, StimulusInput,
    TurnDeltaPayload, TurnExpressionPayload, TurnFailure, TurnPhase, TurnStatePayload,
    WelcomePayload,
};
use ene_protocol::envelope::{
    ALL_CLOSE_CODES, ControlCloseCode, MAX_CONTROL_FRAME_BYTES, PROTOCOL_VERSION, RawEnvelope,
    SUPPORTED_VERSIONS,
};
use ene_protocol::http::ErrorResponse;
use serde_json::{Value, json};
use utoipa::Modify;
use utoipa::openapi::path::{Operation, ParameterIn};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{Components, Content, OpenApi, Ref, RefOr, ResponseBuilder};

/// The security scheme name every paired `/v1/*` call names in `security`.
pub const BEARER_AUTH: &str = "bearer_auth";

/// The OpenAPI 3.1 root of the whole `/v1/*` surface.
///
/// The paths and the schemas they reach are not listed here: they come from the
/// handlers themselves through [`http::api_router`]. What this root adds is the
/// parts no handler can state — the title, the tag table, the bearer scheme and
/// the Control WS frame types, which have no HTTP operation of their own.
#[derive(Debug, utoipa::OpenApi)]
#[openapi(
    info(
        title = "ene-host API",
        description = "HTTP + Control WebSocket API for ene-host"
    ),
    tags(
        (name = "system", description = "Whether this host is up and which protocol versions it speaks"),
        (name = "pairings", description = "One-time invites that a new device redeems for a token"),
        (name = "clients", description = "The devices paired with this host"),
        (name = "nodes", description = "Paired nodes and whether they may take tool calls"),
        (name = "blobs", description = "Short-lived binaries traveling beside the JSON Control WS"),
        (name = "avatars", description = "Content-addressed avatar models"),
        (name = "companions", description = "The companions living on this host"),
        (name = "chat", description = "The dialogue: sentences, stimuli, turns and history"),
        (name = "providers", description = "Model provider connections, model assignments and usage"),
        (name = "plugins", description = "Host plugins, their settings and their stored data"),
        (name = "settings", description = "Host-wide settings and the online backup of the database"),
        (name = "resources", description = "The typed standard resource routes over the enabled plugins")
    ),
    modifiers(&SecurityAddon),
    components(schemas(
        // The Control WS frames and the payloads they carry: one set of
        // schemas for both transports, shared with the AsyncAPI document.
        ClientControlFrame,
        ServerControlFrame,
        ClientControlMessage,
        ServerControlMessage,
        RawEnvelope,
        ControlCloseCode,
        HelloAuth,
        HelloPayload,
        PresenceCaps,
        NodeCaps,
        ClientUpdatePayload,
        StimulusInput,
        WelcomePayload,
        ReplyPayload,
        StateSnapshotPayload,
        StateSettingsPayload,
        CompanionState,
        PresenceState,
        NodeState,
        ActiveTurnState,
        TurnPhase,
        TurnFailure,
        TurnStatePayload,
        TurnDeltaPayload,
        TurnExpressionPayload,
        ChatMessagePayload,
        MessageCause,
        MessageInput,
        ConnectionRecordView,
        ConnectionCheckView,
        ModelAssignmentEntry,
        PluginSettingsView,
        // The one refusal body both transports send.
        ErrorResponse,
        ErrorPayload
    ))
)]
pub struct ApiDoc;

/// Registers the bearer scheme every paired call names.
#[derive(Clone, Copy, Debug)]
struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut OpenApi) {
        let components = openapi.components.get_or_insert_with(Components::default);
        components.add_security_scheme(
            BEARER_AUTH,
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("opaque")
                    .description(Some(
                        "The device token `POST /v1/pairings/redeem` issued, as \
                         `Authorization: Bearer <token>`.",
                    ))
                    .build(),
            ),
        );
    }
}

/// The OpenAPI 3.1 document of the whole `/v1/*` surface.
///
/// It is the route tree [`http::router`] serves, rendered: no live
/// [`HostState`](super::state::HostState), store or state folder is needed, so
/// `ene-host openapi` answers at once.
pub fn openapi() -> OpenApi {
    let mut document = http::api_router(None).split_for_parts().1;
    tidy(&mut document);
    document
}

/// Tidies the parts no handler states.
///
/// 1. Drops the nameless license utoipa derives from an unset `CARGO_PKG_LICENSE`.
/// 2. Attaches the shared `default` [`ErrorResponse`] to every operation so
///    generated clients type error branches automatically without repeating it
///    on every handler.
/// 3. Replaces typed identifier path parameters (`companion_id`, `client_id`,
///    `blob_id`, `utterance_id`, `turn_id`, `connection_id`, `plugin_id`) with
///    `$ref` pointers to their component schemas so Rust and non-Rust clients
///    bind strong identifier types directly from the OpenAPI spec.
pub fn tidy(document: &mut OpenApi) {
    let nameless = document
        .info
        .license
        .as_ref()
        .is_some_and(|license| license.name.trim().is_empty());
    if nameless {
        document.info.license = None;
    }

    for path_item in document.paths.paths.values_mut() {
        for operation in [
            path_item.get.as_mut(),
            path_item.put.as_mut(),
            path_item.post.as_mut(),
            path_item.delete.as_mut(),
            path_item.options.as_mut(),
            path_item.head.as_mut(),
            path_item.patch.as_mut(),
            path_item.trace.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            attach_default_error(operation);
            refine_path_id_params(operation);
        }
    }
}

/// Attaches a `default` JSON [`ErrorResponse`] to `operation` when absent.
fn attach_default_error(operation: &mut Operation) {
    let error_ref = RefOr::Ref(Ref::from_schema_name("ErrorResponse"));
    let response = ResponseBuilder::new()
        .description("Typed error response")
        .content("application/json", Content::new(Some(error_ref)))
        .build();
    operation
        .responses
        .responses
        .entry("default".to_owned())
        .or_insert_with(|| RefOr::T(response));
}

/// Maps well-known path parameter names to their canonical ID component schemas.
fn refine_path_id_params(operation: &mut Operation) {
    let Some(parameters) = operation.parameters.as_mut() else {
        return;
    };
    for param in parameters {
        let RefOr::T(parameter) = param else {
            continue;
        };
        if parameter.parameter_in != ParameterIn::Path {
            continue;
        }
        let schema_name = match parameter.name.as_str() {
            "companion_id" => Some("CompanionId"),
            "client_id" => Some("ClientId"),
            "blob_id" => Some("BlobId"),
            "utterance_id" => Some("UtteranceId"),
            "turn_id" => Some("TurnId"),
            "connection_id" => Some("ConnectionId"),
            "plugin_id" => Some("PluginId"),
            _ => None,
        };
        if let Some(name) = schema_name {
            parameter.schema = Some(RefOr::Ref(Ref::from_schema_name(name)));
        }
    }
}

/// [`openapi`] as the bytes `schemas/openapi.json` holds.
pub fn openapi_json() -> anyhow::Result<String> {
    json_of(&openapi())
}

/// `document` as pretty-printed, newline-terminated JSON: one stable byte
/// sequence per build, so the checked-in file can be compared verbatim.
pub fn json_of(document: &OpenApi) -> anyhow::Result<String> {
    Ok(terminated(serde_json::to_string_pretty(document)?))
}

/// The AsyncAPI 3.0 document of the Control WS.
///
/// The frames' schemas are copied from [`openapi`], not restated: the same
/// `ClientControlFrame` and `ServerControlFrame` a WebSocket client decodes are
/// the ones the OpenAPI document publishes.
pub fn asyncapi() -> anyhow::Result<Value> {
    let mut rendered = serde_json::to_value(openapi())?;
    let schemas = rendered["components"]["schemas"].take();
    Ok(json!({
        "asyncapi": "3.0.0",
        "info": {
            "title": "ene-host Control WebSocket API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "The Control WS of ene-host: pure JSON text frames carrying \
                            notifications, snapshots and `Node` traffic. A reconnect starts \
                            from a snapshot plus the missing history; no event is replayed.",
        },
        "channels": {
            "control": {
                "address": http::CONTROL_WS_PATH,
                "messages": {
                    "clientFrame": { "$ref": "#/components/messages/ClientControlFrame" },
                    "serverFrame": { "$ref": "#/components/messages/ServerControlFrame" },
                },
            },
        },
        "operations": {
            "sendControlFrame": {
                "action": "send",
                "channel": { "$ref": "#/channels/control" },
                "messages": [{ "$ref": "#/channels/control/messages/clientFrame" }],
            },
            "receiveControlFrame": {
                "action": "receive",
                "channel": { "$ref": "#/channels/control" },
                "messages": [{ "$ref": "#/channels/control/messages/serverFrame" }],
            },
        },
        "components": {
            "messages": {
                "ClientControlFrame": {
                    "name": "ClientControlFrame",
                    "title": "A frame a client sends on the Control WS",
                    "contentType": "application/json",
                    "payload": { "$ref": "#/components/schemas/ClientControlFrame" },
                },
                "ServerControlFrame": {
                    "name": "ServerControlFrame",
                    "title": "A frame the host sends on the Control WS",
                    "contentType": "application/json",
                    "payload": { "$ref": "#/components/schemas/ServerControlFrame" },
                },
            },
            "schemas": schemas,
        },
        "x-ene-protocol": {
            "protocol_version": PROTOCOL_VERSION,
            "supported_versions": SUPPORTED_VERSIONS,
            "max_frame_bytes": MAX_CONTROL_FRAME_BYTES,
            "close_codes": close_codes(),
        },
    }))
}

/// [`asyncapi`] as the bytes `schemas/asyncapi.json` holds.
pub fn asyncapi_json() -> anyhow::Result<String> {
    Ok(terminated(serde_json::to_string_pretty(&asyncapi()?)?))
}

/// Every documented Control WS close code, from the one table
/// [`ene_protocol::envelope`] defines, so a client author reads the same
/// numbers and the same reconnect rule the host closes with.
fn close_codes() -> Vec<Value> {
    ALL_CLOSE_CODES
        .iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "code": spec.code.code(),
                "reconnect": spec.reconnect,
                "description": spec.description,
            })
        })
        .collect()
}

/// `json` with the trailing newline both documents end with.
fn terminated(json: String) -> String {
    let mut terminated = json;
    terminated.push('\n');
    terminated
}
