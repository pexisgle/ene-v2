//! The bidirectional JSON-RPC 2.0 codec resident sidecar plugins speak over
//! `stdio`: one JSON object per line (NDJSON), requests and notifications in
//! both directions. `stderr` is reserved for structured logs.
//!
//! The control plane carries only lightweight messages; token, audio and
//! image streams go over the local HTTP endpoint a provider plugin returns
//! from `provider/open` (see `docs/design/plugins.md` 5-2).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The only JSON-RPC version this contract speaks.
pub const JSONRPC_VERSION: &str = "2.0";

/// The method names of the plugin contract (`docs/design/plugins.md` 5-2).
pub mod method {
    // Host → Plugin.
    /// Enable the plugin: carries the `PluginDescriptor` and the settings.
    pub const PLUGIN_INITIALIZE: &str = "plugin/initialize";
    /// Disable, update or remove the plugin.
    pub const PLUGIN_SHUTDOWN: &str = "plugin/shutdown";
    /// Run one subscribed hook; params are a `HookInput`, the result a
    /// `HookOutput`.
    pub const HOOK_INVOKE: &str = "hook/invoke";
    /// Continue a call suspended by `before_tool`.
    pub const HOOK_RESUME_INTERACTION: &str = "hook/resume_interaction";
    /// Execute one of the plugin's tools.
    pub const TOOL_CALL: &str = "tool/call";
    /// Run one `POST /v1/plugins/{id}/action` action.
    pub const ACTION_INVOKE: &str = "action/invoke";
    /// Ask for the local HTTP data-plane endpoint of a connection.
    pub const PROVIDER_OPEN: &str = "provider/open";
    /// Provider install / removal lifecycle (`model_lifecycle` capability).
    pub const PROVIDER_LIFECYCLE: &str = "provider/lifecycle";
    /// Start one run of a declared work harness.
    pub const WORK_START: &str = "work/start";
    /// Feed an instruction into a running work run.
    pub const WORK_INPUT: &str = "work/input";
    /// Cancel a running work run.
    pub const WORK_CANCEL: &str = "work/cancel";

    // Plugin → Host (core callbacks).
    /// Read one key of the plugin's KV area.
    pub const HOST_STORAGE_GET: &str = "host/storage.get";
    /// Write one key of the plugin's KV area.
    pub const HOST_STORAGE_SET: &str = "host/storage.set";
    /// Delete one key of the plugin's KV area.
    pub const HOST_STORAGE_DELETE: &str = "host/storage.delete";
    /// List the keys of the plugin's KV area.
    pub const HOST_STORAGE_LIST: &str = "host/storage.list";
    /// Call a model through a declared `model_slots` slot.
    pub const HOST_MODEL_CALL: &str = "host/model.call";
    /// Read-only search over a companion's own timeline.
    pub const HOST_HISTORY_SEARCH: &str = "host/history.search";
    /// Forget a message range of a companion's timeline.
    pub const HOST_TIMELINE_FORGET: &str = "host/timeline.forget";
    /// Restore a forgotten message range.
    pub const HOST_TIMELINE_RESTORE: &str = "host/timeline.restore";
    /// Emit a stimulus (`stimulus_sources: true` only).
    pub const HOST_STIMULUS_EMIT: &str = "host/stimulus.emit";
    /// Ask the core to update `model_assignments` (`model_lifecycle` only).
    pub const HOST_MODEL_ASSIGNMENTS_APPLY: &str = "host/model_assignments.apply";
    /// Search the available tools (progressive disclosure).
    pub const HOST_TOOL_SEARCH: &str = "host/tool.search";
    /// Load full tool definitions.
    pub const HOST_TOOL_LOAD: &str = "host/tool.load";
    /// Run one tool through the unified pipeline.
    pub const HOST_TOOL_CALL: &str = "host/tool.call";
    /// Report a work run's progress.
    pub const HOST_WORK_REPORT: &str = "host/work.report";
    /// Ask the person a question on behalf of a work run.
    pub const HOST_WORK_ASK: &str = "host/work.ask";
    /// Save a work run's checkpoint state.
    pub const HOST_WORK_SAVE_STATE: &str = "host/work.save_state";
    /// End a work run with its result.
    pub const HOST_WORK_FINISH: &str = "host/work.finish";

    // Lightweight text-only providers may stream deltas as notifications
    // instead of opening a local HTTP endpoint.
    /// One streamed chunk of a lightweight provider.
    pub const STREAM_CHUNK: &str = "stream/chunk";
}

/// The id of a request or response: a number or a string. Notifications
/// carry none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
}

impl From<i64> for RpcId {
    fn from(value: i64) -> Self {
        Self::Number(value)
    }
}

impl From<&str> for RpcId {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

/// One JSON-RPC 2.0 request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub id: RpcId,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RpcRequest {
    /// A request at [`JSONRPC_VERSION`].
    pub fn new(id: RpcId, method: &str, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            method: method.to_owned(),
            params,
        }
    }

    /// The request as one NDJSON line.
    pub fn encode_line(&self) -> anyhow::Result<String> {
        encode(self)
    }
}

/// One JSON-RPC 2.0 error object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl RpcError {
    /// Invalid JSON was received.
    pub const PARSE_ERROR: i64 = -32700;
    /// The JSON sent is not a valid request object.
    pub const INVALID_REQUEST: i64 = -32600;
    /// The method does not exist or is not available.
    pub const METHOD_NOT_FOUND: i64 = -32601;
    /// The method was found but the params are invalid.
    pub const INVALID_PARAMS: i64 = -32602;
    /// The method ran but failed inside.
    pub const INTERNAL_ERROR: i64 = -32603;

    /// An error without `data`.
    pub fn new(code: i64, message: &str) -> Self {
        Self {
            code,
            message: message.to_owned(),
            data: None,
        }
    }

    /// An [`RpcError::INTERNAL_ERROR`] with a message.
    pub fn internal(message: &str) -> Self {
        Self::new(Self::INTERNAL_ERROR, message)
    }

    /// An [`RpcError::INVALID_PARAMS`] with a message.
    pub fn invalid_params(message: &str) -> Self {
        Self::new(Self::INVALID_PARAMS, message)
    }
}

/// One JSON-RPC 2.0 response: exactly one of `result` and `error`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: RpcId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    /// A successful response.
    pub fn success(id: RpcId, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// A failed response.
    pub fn failure(id: RpcId, error: RpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(error),
        }
    }

    /// The response as one NDJSON line.
    pub fn encode_line(&self) -> anyhow::Result<String> {
        encode(self)
    }
}

/// One JSON-RPC 2.0 notification: a method call without an id, answered by
/// nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl RpcNotification {
    /// A notification at [`JSONRPC_VERSION`].
    pub fn new(method: &str, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.to_owned(),
            params,
        }
    }

    /// The notification as one NDJSON line.
    pub fn encode_line(&self) -> anyhow::Result<String> {
        encode(self)
    }
}

/// One decoded NDJSON line.
#[derive(Clone, Debug, PartialEq)]
pub enum RpcMessage {
    Request(RpcRequest),
    Response(RpcResponse),
    Notification(RpcNotification),
}

impl RpcMessage {
    /// The message as one NDJSON line.
    pub fn encode_line(&self) -> anyhow::Result<String> {
        match self {
            Self::Request(request) => request.encode_line(),
            Self::Response(response) => response.encode_line(),
            Self::Notification(notification) => notification.encode_line(),
        }
    }
}

/// Serializes one message to a single line, rejecting any raw newline that
/// would break the NDJSON framing.
fn encode<T: Serialize>(message: &T) -> anyhow::Result<String> {
    let line = serde_json::to_string(message)?;
    anyhow::ensure!(
        !line.contains('\n') && !line.contains('\r'),
        "encoded JSON-RPC message contains a raw newline"
    );
    Ok(line)
}

/// Decodes one NDJSON line into a request, response or notification.
///
/// Rejects batches, wrong versions and responses that carry both or neither
/// of `result` and `error`.
pub fn decode_line(line: &str) -> anyhow::Result<RpcMessage> {
    anyhow::ensure!(
        !line.trim().is_empty(),
        "empty line is not a JSON-RPC message"
    );
    let value: Value = serde_json::from_str(line)?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("a JSON-RPC message must be one JSON object"))?;
    let version = object.get("jsonrpc").and_then(Value::as_str);
    anyhow::ensure!(
        version == Some(JSONRPC_VERSION),
        "jsonrpc must be \"{JSONRPC_VERSION}\""
    );
    if object.contains_key("method") {
        if object.contains_key("id") {
            let request: RpcRequest = serde_json::from_value(value)?;
            return Ok(RpcMessage::Request(request));
        }
        let notification: RpcNotification = serde_json::from_value(value)?;
        return Ok(RpcMessage::Notification(notification));
    }
    anyhow::ensure!(
        object.contains_key("id"),
        "a JSON-RPC response must carry an id"
    );
    let response: RpcResponse = serde_json::from_value(value)?;
    anyhow::ensure!(
        response.result.is_some() != response.error.is_some(),
        "a JSON-RPC response must carry exactly one of result and error"
    );
    Ok(RpcMessage::Response(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_roundtrips_through_one_line() -> anyhow::Result<()> {
        let request = RpcRequest::new(
            RpcId::Number(1),
            method::HOOK_INVOKE,
            json!({"event": "before_turn", "input": {}}),
        );
        let line = request.encode_line()?;
        assert!(!line.contains('\n'));
        let decoded = decode_line(&line)?;
        assert_eq!(decoded, RpcMessage::Request(request));

        let string_id = RpcRequest::new(RpcId::from("abc"), method::PLUGIN_SHUTDOWN, Value::Null);
        let decoded = decode_line(&string_id.encode_line()?)?;
        assert_eq!(decoded, RpcMessage::Request(string_id));
        Ok(())
    }

    #[test]
    fn notification_roundtrips_through_one_line() -> anyhow::Result<()> {
        let notification = RpcNotification::new(method::STREAM_CHUNK, json!({"text": "hi"}));
        let line = notification.encode_line()?;
        assert!(!line.contains('\n'));
        let decoded = decode_line(&line)?;
        assert_eq!(decoded, RpcMessage::Notification(notification));
        Ok(())
    }

    #[test]
    fn success_and_error_responses_roundtrip() -> anyhow::Result<()> {
        let success = RpcResponse::success(RpcId::Number(7), json!({"ok": true}));
        let line = success.encode_line()?;
        assert!(!line.contains("error"));
        assert_eq!(decode_line(&line)?, RpcMessage::Response(success));

        let failure = RpcResponse::failure(
            RpcId::from("req-1"),
            RpcError::new(RpcError::METHOD_NOT_FOUND, "no such method"),
        );
        let line = failure.encode_line()?;
        assert!(!line.contains("\"result\""));
        let decoded = decode_line(&line)?;
        assert_eq!(decoded, RpcMessage::Response(failure));
        match decoded {
            RpcMessage::Response(response) => {
                let error = response.error.expect("error response");
                assert_eq!(error.code, -32601);
                assert_eq!(error.message, "no such method");
            }
            other => panic!("expected a response, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn decode_rejects_malformed_lines() {
        assert!(decode_line("").is_err());
        assert!(decode_line("   ").is_err());
        assert!(decode_line("not json").is_err());
        assert!(decode_line("[1, 2]").is_err(), "batches are refused");
        assert!(
            decode_line(r#"{"jsonrpc": "1.0", "id": 1, "method": "m"}"#).is_err(),
            "wrong version"
        );
        assert!(
            decode_line(r#"{"jsonrpc": "2.0", "id": 1, "result": null, "error": null}"#).is_err(),
            "both result and error are null"
        );
        assert!(
            decode_line(
                r#"{"jsonrpc": "2.0", "id": 1, "result": {}, "error": {"code": 1, "message": "x"}}"#
            )
            .is_err(),
            "both result and error present"
        );
        assert!(
            decode_line(r#"{"jsonrpc": "2.0", "result": {}}"#).is_err(),
            "response without id"
        );
    }

    #[test]
    fn decode_distinguishes_request_from_notification() -> anyhow::Result<()> {
        let with_id = decode_line(
            r#"{"jsonrpc": "2.0", "id": 3, "method": "host/storage.get", "params": {"key": "k"}}"#,
        )?;
        match with_id {
            RpcMessage::Request(request) => {
                assert_eq!(request.id, RpcId::Number(3));
                assert_eq!(request.method, method::HOST_STORAGE_GET);
                assert_eq!(request.params["key"], json!("k"));
            }
            other => panic!("expected a request, got {other:?}"),
        }
        let without_id = decode_line(
            r#"{"jsonrpc": "2.0", "method": "stream/chunk", "params": {"text": "x"}}"#,
        )?;
        match without_id {
            RpcMessage::Notification(notification) => {
                assert_eq!(notification.method, method::STREAM_CHUNK);
            }
            other => panic!("expected a notification, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn host_to_plugin_method_names_match_the_design() {
        assert_eq!(method::PLUGIN_INITIALIZE, "plugin/initialize");
        assert_eq!(method::PLUGIN_SHUTDOWN, "plugin/shutdown");
        assert_eq!(method::HOOK_INVOKE, "hook/invoke");
        assert_eq!(method::HOOK_RESUME_INTERACTION, "hook/resume_interaction");
        assert_eq!(method::TOOL_CALL, "tool/call");
        assert_eq!(method::ACTION_INVOKE, "action/invoke");
        assert_eq!(method::PROVIDER_OPEN, "provider/open");
        assert_eq!(method::PROVIDER_LIFECYCLE, "provider/lifecycle");
        assert_eq!(method::WORK_START, "work/start");
        assert_eq!(method::WORK_INPUT, "work/input");
        assert_eq!(method::WORK_CANCEL, "work/cancel");
    }

    #[test]
    fn plugin_to_host_method_names_match_the_design() {
        assert_eq!(method::HOST_STORAGE_GET, "host/storage.get");
        assert_eq!(method::HOST_STORAGE_SET, "host/storage.set");
        assert_eq!(method::HOST_STORAGE_DELETE, "host/storage.delete");
        assert_eq!(method::HOST_STORAGE_LIST, "host/storage.list");
        assert_eq!(method::HOST_MODEL_CALL, "host/model.call");
        assert_eq!(method::HOST_HISTORY_SEARCH, "host/history.search");
        assert_eq!(method::HOST_TIMELINE_FORGET, "host/timeline.forget");
        assert_eq!(method::HOST_TIMELINE_RESTORE, "host/timeline.restore");
        assert_eq!(method::HOST_STIMULUS_EMIT, "host/stimulus.emit");
        assert_eq!(
            method::HOST_MODEL_ASSIGNMENTS_APPLY,
            "host/model_assignments.apply"
        );
        assert_eq!(method::HOST_TOOL_SEARCH, "host/tool.search");
        assert_eq!(method::HOST_TOOL_LOAD, "host/tool.load");
        assert_eq!(method::HOST_TOOL_CALL, "host/tool.call");
        assert_eq!(method::HOST_WORK_REPORT, "host/work.report");
        assert_eq!(method::HOST_WORK_ASK, "host/work.ask");
        assert_eq!(method::HOST_WORK_SAVE_STATE, "host/work.save_state");
        assert_eq!(method::HOST_WORK_FINISH, "host/work.finish");
        assert_eq!(method::STREAM_CHUNK, "stream/chunk");
    }

    #[test]
    fn error_constructors_use_the_standard_codes() {
        assert_eq!(RpcError::PARSE_ERROR, -32700);
        assert_eq!(RpcError::INVALID_REQUEST, -32600);
        assert_eq!(RpcError::METHOD_NOT_FOUND, -32601);
        assert_eq!(RpcError::INVALID_PARAMS, -32602);
        assert_eq!(RpcError::INTERNAL_ERROR, -32603);
        assert_eq!(RpcError::internal("boom").code, -32603);
        assert_eq!(RpcError::invalid_params("bad").code, -32602);
        assert_eq!(RpcError::new(1, "x").data, None);
    }
}
