//! Shared LLM configuration and message types for Wasm plugins.
//!
//! The host owns credentials and authorizes every HTTP exchange. Plugins receive
//! no credential values and cannot choose the grant/purpose attached to a job.
use serde::{Deserialize, Serialize};

/// What an LLM provider supports beyond the request/response base.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmCapabilities {
    /// Whether the provider streams its reply as it generates.
    pub streaming_text: bool,
    /// Whether the provider can list the models it serves.
    #[serde(default)]
    pub model_list: bool,
    /// Whether the plugin can ask for tool calls. A plugin that cannot is
    /// offered no tools, so a host never waits on a call it will not get.
    #[serde(default)]
    pub tool_calls: bool,
    /// Whether the plugin accepts `GenerateHttp`: an OpenAI-compatible HTTP
    /// request forwarded through the broker, answered with HTTP chunks. This
    /// keeps existing transport-only extensions compatible.
    #[serde(default)]
    pub openai_http: bool,
    /// Whether the plugin accepts a normalized one-turn Generate operation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub generate: bool,
}

/// How the host attaches a credential to a provider request.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthProfile {
    /// No credential is sent.
    None,
    /// An `Authorization: Bearer` header.
    Bearer,
    /// A credential header the provider names.
    Header {
        /// Header name the credential is sent in.
        name: String,
    },
    /// Exchange the connection credential at a host-owned OAuth token endpoint.
    TokenExchange {
        /// Absolute token endpoint. The host sends the grant only to this URL.
        token_endpoint: String,
        /// Form field holding the stored credential, e.g. `client_secret` or `refresh_token`.
        credential_field: String,
        /// Public form values, such as `grant_type`, `client_id` and `scope`.
        parameters: std::collections::BTreeMap<String, String>,
        /// Optional JSON pointer to the access token (default `/access_token`).
        #[serde(default)]
        access_token_pointer: Option<String>,
    },
    /// A query parameter the provider names.
    ///
    /// The host refuses it: a credential in a URL reaches access logs the
    /// plugin cannot clear. The variant stays so a manifest that asks for it is
    /// rejected with a reason instead of failing to parse.
    Query {
        /// Parameter name the credential is sent in.
        name: String,
    },
}

/// A model a provider offers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    /// Model id passed to the provider.
    #[serde(default)]
    pub id: String,
    /// Model name shown to the operator.
    #[serde(default)]
    pub name: String,
}

/// Host-enforced intermediary routing; plugin-supplied HTTP bodies cannot override it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerRouting {
    /// Send the request straight to the provider endpoint.
    #[default]
    Direct,
    /// Route through OpenRouter, limited to the listed upstreams.
    OpenRouter {
        /// Upstream provider ids the request may be routed to.
        only: Vec<String>,
    },
}
