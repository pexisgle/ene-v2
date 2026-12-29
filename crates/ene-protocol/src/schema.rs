//! JSON Schema generation for the top-level protocol contracts.
//!
//! [`protocol_schemas`] is the single definition source `docs/api.md`
//! asks for: every schema is generated from the same Rust types the host and
//! the clients serialize, so a schema can never drift from the wire format.

use crate::control::{ClientControlMessage, ServerControlMessage};
use crate::envelope::RawEnvelope;
use crate::http::{
    BackupRequest, BackupResponse, BlobUploadResponse, ChatSendRequest, ClientSummary,
    CreatePairingRequest, CreatePairingResponse, ErrorResponse, HealthResponse,
    HistoryEraseResponse, HistoryQuery, HistoryResponse, HostSettingsView,
    InteractionAnswerRequest, PairingListResponse, PairingPollResponse, PluginActionRequest,
    PluginActionResponse, PutCompanionRequest, PutConnectionRequest, PutHostSettingsRequest,
    PutModelAssignmentsRequest, PutPluginRequest, SetNodeEnabledRequest, StimulusRequest,
    UsageQuery, UsageResponse,
};
use crate::voice::{ClientVoiceMessage, ServerVoiceMessage};
use schemars::JsonSchema;

/// The JSON Schemas of the top-level protocol contracts, keyed by contract
/// name: the common envelope, the four WebSocket message directions, and
/// every `/v1/*` request and response body.
pub fn protocol_schemas() -> serde_json::Value {
    let mut schemas = serde_json::Map::new();
    schemas.insert("envelope".to_owned(), schema_of::<RawEnvelope>());
    schemas.insert(
        "control.client".to_owned(),
        schema_of::<ClientControlMessage>(),
    );
    schemas.insert(
        "control.server".to_owned(),
        schema_of::<ServerControlMessage>(),
    );
    schemas.insert("voice.client".to_owned(), schema_of::<ClientVoiceMessage>());
    schemas.insert("voice.server".to_owned(), schema_of::<ServerVoiceMessage>());
    schemas.insert("http.health".to_owned(), schema_of::<HealthResponse>());
    schemas.insert("http.error".to_owned(), schema_of::<ErrorResponse>());
    schemas.insert(
        "http.pairing.create_request".to_owned(),
        schema_of::<CreatePairingRequest>(),
    );
    schemas.insert(
        "http.pairing.create_response".to_owned(),
        schema_of::<CreatePairingResponse>(),
    );
    schemas.insert(
        "http.pairing.list_response".to_owned(),
        schema_of::<PairingListResponse>(),
    );
    schemas.insert(
        "http.pairing.poll_response".to_owned(),
        schema_of::<PairingPollResponse>(),
    );
    schemas.insert("http.clients".to_owned(), schema_of::<ClientSummary>());
    schemas.insert(
        "http.nodes.set_enabled_request".to_owned(),
        schema_of::<SetNodeEnabledRequest>(),
    );
    schemas.insert(
        "http.settings.host_view".to_owned(),
        schema_of::<HostSettingsView>(),
    );
    schemas.insert(
        "http.settings.host_put_request".to_owned(),
        schema_of::<PutHostSettingsRequest>(),
    );
    schemas.insert(
        "http.backup.request".to_owned(),
        schema_of::<BackupRequest>(),
    );
    schemas.insert(
        "http.backup.response".to_owned(),
        schema_of::<BackupResponse>(),
    );
    schemas.insert(
        "http.blobs.upload_response".to_owned(),
        schema_of::<BlobUploadResponse>(),
    );
    schemas.insert(
        "http.companions.put_request".to_owned(),
        schema_of::<PutCompanionRequest>(),
    );
    schemas.insert(
        "http.chat.send_request".to_owned(),
        schema_of::<ChatSendRequest>(),
    );
    schemas.insert(
        "http.stimuli.request".to_owned(),
        schema_of::<StimulusRequest>(),
    );
    schemas.insert("http.history.query".to_owned(), schema_of::<HistoryQuery>());
    schemas.insert(
        "http.history.response".to_owned(),
        schema_of::<HistoryResponse>(),
    );
    schemas.insert(
        "http.interactions.answer_request".to_owned(),
        schema_of::<InteractionAnswerRequest>(),
    );
    schemas.insert(
        "http.connections.put_request".to_owned(),
        schema_of::<PutConnectionRequest>(),
    );
    schemas.insert(
        "http.models.put_assignments_request".to_owned(),
        schema_of::<PutModelAssignmentsRequest>(),
    );
    schemas.insert("http.usage.query".to_owned(), schema_of::<UsageQuery>());
    schemas.insert(
        "http.usage.response".to_owned(),
        schema_of::<UsageResponse>(),
    );
    schemas.insert(
        "http.plugins.put_request".to_owned(),
        schema_of::<PutPluginRequest>(),
    );
    schemas.insert(
        "http.plugins.action_request".to_owned(),
        schema_of::<PluginActionRequest>(),
    );
    schemas.insert(
        "http.plugins.action_response".to_owned(),
        schema_of::<PluginActionResponse>(),
    );
    schemas.insert(
        "http.history.erase_response".to_owned(),
        schema_of::<HistoryEraseResponse>(),
    );
    serde_json::Value::Object(schemas)
}

/// The schema of one contract, or `null` if it cannot be serialized.
fn schema_of<T: JsonSchema>() -> serde_json::Value {
    match serde_json::to_value(schemars::schema_for!(T)) {
        Ok(schema) => schema,
        Err(_) => serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_cover_the_top_level_contracts() {
        let schemas = protocol_schemas();
        let object = schemas.as_object().expect("schemas are an object");
        for key in [
            "envelope",
            "control.client",
            "control.server",
            "voice.client",
            "voice.server",
            "http.health",
            "http.error",
            "http.chat.send_request",
            "http.stimuli.request",
            "http.history.response",
            "http.usage.response",
            "http.plugins.action_request",
            "http.history.erase_response",
            "http.settings.host_view",
            "http.settings.host_put_request",
            "http.backup.request",
            "http.backup.response",
        ] {
            let schema = object.get(key).unwrap_or_else(|| panic!("missing {key}"));
            assert!(schema.is_object(), "{key} is not a schema object");
        }
    }

    #[test]
    fn the_server_schema_names_the_new_shapes() {
        let schemas = protocol_schemas();
        let server = schemas["control.server"].to_string();
        // InteractionDisplay::Badge, MessageInput::Typed, TurnPhase::Thinking.
        for value in ["badge", "typed", "thinking"] {
            assert!(server.contains(value), "control.server misses {value}");
        }
        // The dropped TurnPhase variants and TurnStreamPhase are gone.
        for removed in ["yielded", "quick_reply"] {
            assert!(
                !server.contains(removed),
                "control.server still carries {removed}"
            );
        }
        // The uniform reply replaced the old stimulus.accepted frame.
        assert!(!server.contains("stimulus.accepted"));
        assert!(server.contains("\"reply\""));
    }

    #[test]
    fn the_control_schemas_name_the_doc_kinds() {
        let schemas = protocol_schemas();
        let client = schemas["control.client"].to_string();
        for kind in [
            "hello",
            "client.update",
            "node.event",
            "node.result",
            "ping",
            "pong",
        ] {
            assert!(client.contains(kind), "control.client misses {kind}");
        }
        for removed in [
            "stimulus.emit",
            "companion.call",
            "companion.dismiss",
            "interaction.answer",
            "interaction.defer",
        ] {
            assert!(
                !client.contains(removed),
                "control.client still carries {removed}"
            );
        }
        let server = schemas["control.server"].to_string();
        for kind in [
            "welcome",
            "error",
            "reply",
            "state.snapshot",
            "state.settings",
            "state.companions",
            "state.presences",
            "state.nodes",
            "state.work_sessions",
            "state.guard",
            "turn.state",
            "turn.delta",
            "turn.expression",
            "chat.message",
            "interaction.open",
            "interaction.closed",
            "node.invoke",
            "node.cancel",
            "watch.set",
            "history.erased",
        ] {
            assert!(server.contains(kind), "control.server misses {kind}");
        }
        let voice = schemas["voice.server"].to_string();
        for kind in [
            "welcome",
            "error",
            "voice.transcript",
            "voice.segment_start",
            "voice.segment_end",
            "voice.end",
            "voice.stop",
        ] {
            assert!(voice.contains(kind), "voice.server misses {kind}");
        }
    }
}
