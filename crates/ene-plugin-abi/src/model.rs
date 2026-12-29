//! The model invocation DTOs shared by the kernel and the provider plugins:
//! the four basic modalities (language, embedding, STT, TTS) plus the
//! connection and model description types a provider plugin answers with.
//! API keys never travel inside these requests; the host keeps them.

use ene_domain::id::{BlobId, ConnectionId};
use ene_domain::types::{EmbeddingPurpose, Modality, ModelPriority, ToolDef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The priority a model call gets when the request does not declare one:
/// ordinary work, yielding to interactive calls.
pub fn default_model_priority() -> ModelPriority {
    ModelPriority::Work
}

/// Who a chat message speaks as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    /// The result of a tool call, bound by `tool_call_id`.
    Tool,
}

/// One part of a chat message or a language answer. Every part may carry
/// `provider_data`: the provider's own data, which the host stores verbatim
/// next to the connection and model that produced it. Only the provider
/// reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePart {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
    Image {
        media_type: String,
        /// The image's bytes: a plugin cannot read the host's blobs.
        #[serde(default)]
        data: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
    ToolResult {
        tool_call_id: String,
        text: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        blob_ids: Vec<BlobId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
}

impl MessagePart {
    /// Clears `provider_data`, e.g. when switching connection or model.
    fn strip_provider_data(&mut self) {
        match self {
            Self::Text { provider_data, .. }
            | Self::Image { provider_data, .. }
            | Self::ToolCall { provider_data, .. }
            | Self::ToolResult { provider_data, .. }
            | Self::Reasoning { provider_data, .. } => *provider_data = None,
        }
    }
}

/// An image as the model reads it. It travels with its bytes, because a plugin
/// cannot read the host's blobs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChatImage {
    pub media_type: String,
    pub data: Vec<u8>,
}

/// One tool call a model asked for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_data: Option<Value>,
}

/// One message of a language request: a role and the parts it is made of.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub parts: Vec<MessagePart>,
}

impl ChatMessage {
    /// A system message of one text part.
    pub fn system(text: impl Into<String>) -> Self {
        Self::text(ChatRole::System, text)
    }

    /// A user message of one text part.
    pub fn user(text: impl Into<String>) -> Self {
        Self::text(ChatRole::User, text)
    }

    /// An assistant message of one text part.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::text(ChatRole::Assistant, text)
    }

    /// A tool message answering the tool call `tool_call_id`.
    pub fn tool_result(
        tool_call_id: impl Into<String>,
        text: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            parts: vec![MessagePart::ToolResult {
                tool_call_id: tool_call_id.into(),
                text: text.into(),
                is_error,
                blob_ids: Vec::new(),
                provider_data: None,
            }],
        }
    }

    fn text(role: ChatRole, text: impl Into<String>) -> Self {
        Self {
            role,
            parts: vec![MessagePart::Text {
                text: text.into(),
                provider_data: None,
            }],
        }
    }

    /// Concatenates the text of every [`MessagePart::Text`] part.
    pub fn text_content(&self) -> String {
        let mut content = String::new();
        for part in &self.parts {
            if let MessagePart::Text { text, .. } = part {
                content.push_str(text);
            }
        }
        content
    }

    /// Clears `provider_data` on every part: one connection's or model's
    /// provider data must not be sent to a different one.
    pub fn strip_provider_data(&mut self) {
        for part in &mut self.parts {
            part.strip_provider_data();
        }
    }
}

/// What one model call consumed. Absent numbers stay absent: the host
/// counts them as unknown rather than guessing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TokenUsage {
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// Only when the provider returned a per-call cost or the person gave a
    /// unit price.
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// Whether `cost_usd` is an estimate rather than a billed amount.
    #[serde(default)]
    pub cost_is_estimate: bool,
}

/// Why a language call stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its answer.
    Stop,
    /// The output limit was reached.
    Length,
    /// The model asked for tool calls.
    ToolCalls,
    /// The model refused the request.
    Refused,
    /// The call failed.
    Error,
    /// The call was cancelled.
    Cancelled,
}

/// How the model may use the tools a language request offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model decides whether to call a tool.
    #[default]
    Auto,
    /// Never call a tool; the tool list stays in place.
    None,
    /// The model must call at least one tool.
    Required,
}

/// How deep the model should reason.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningDepth {
    /// The provider's own default depth.
    #[default]
    Default,
    /// Minimal reasoning.
    Minimal,
    /// A named reasoning level of the provider.
    Level(String),
}

/// One language model call. `model` names the model or, on
/// `host/model.call`, the declared model slot to resolve.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LanguageRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub tools: Vec<ToolDef>,
    #[serde(default)]
    pub tool_choice: ToolChoice,
    /// The JSON Schema the answer must match, when one is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub reasoning: ReasoningDepth,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default = "default_model_priority")]
    pub priority: ModelPriority,
    /// Use only local connections; never fail over to a cloud model.
    #[serde(default)]
    pub local_only: bool,
}

/// One streamed piece of a language answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LanguageDelta {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
    },
    ToolCall {
        call: ModelToolCall,
    },
    Usage {
        usage: TokenUsage,
    },
    Done {
        stop_reason: StopReason,
        /// The provider's own stop reason, when it gave one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_stop_reason: Option<String>,
    },
}

/// The collected answer of a language call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LanguageResponse {
    pub parts: Vec<MessagePart>,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    pub stop_reason: StopReason,
    /// The provider's own stop reason, when it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
}

impl LanguageResponse {
    /// Concatenates the text of every [`MessagePart::Text`] part.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for part in &self.parts {
            if let MessagePart::Text {
                text: part_text, ..
            } = part
            {
                text.push_str(part_text);
            }
        }
        text
    }

    /// The tool calls of every [`MessagePart::ToolCall`] part.
    pub fn tool_calls(&self) -> Vec<ModelToolCall> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                MessagePart::ToolCall {
                    id,
                    name,
                    arguments,
                    provider_data,
                } => Some(ModelToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    provider_data: provider_data.clone(),
                }),
                _ => None,
            })
            .collect()
    }
}

/// One embedding call. `purpose` selects which side of the vector space the
/// vectors belong to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EmbeddingRequest {
    pub model: String,
    pub input: Vec<String>,
    pub purpose: EmbeddingPurpose,
    #[serde(default = "default_model_priority")]
    pub priority: ModelPriority,
    #[serde(default)]
    pub local_only: bool,
}

/// The answer of an embedding call. `space_id` identifies the vector space
/// (connection, model, settings, preprocessing version) the vectors live in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EmbeddingResponse {
    pub vectors: Vec<Vec<f32>>,
    pub space_id: String,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
}

/// One speech-to-text call over 16 kHz mono PCM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SttRequest {
    pub model: String,
    pub pcm_s16le: Vec<u8>,
    pub sample_rate: u32,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default = "default_model_priority")]
    pub priority: ModelPriority,
}

/// The answer of a speech-to-text call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SttResponse {
    pub text: String,
    pub duration_seconds: f64,
}

/// One text-to-speech call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TtsRequest {
    pub model: String,
    pub text: String,
    /// Provider-specific voice settings (speaker, speed, style tags).
    #[serde(default)]
    pub voice_settings: Map<String, Value>,
    #[serde(default = "default_model_priority")]
    pub priority: ModelPriority,
}

/// The answer of a text-to-speech call: 24 kHz mono PCM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TtsResponse {
    pub pcm_s16le: Vec<u8>,
    pub sample_rate: u32,
    pub characters: u64,
}

/// How the host reaches one provider connection. The API key is filled in
/// by the host at call time and is never stored in a plugin's own state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderConnectionConfig {
    pub connection_id: ConnectionId,
    /// The provider type id the plugin declared in `providers`.
    pub adapter: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    pub settings: Map<String, Value>,
}

/// One model a provider connection offers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderModelInfo {
    pub id: String,
    pub label: String,
    pub modalities: Vec<Modality>,
    #[serde(default)]
    pub context_length: Option<u32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub supports_images: bool,
    #[serde(default)]
    pub supports_tools: bool,
}

/// The local HTTP endpoint a provider plugin hands the host for the data
/// plane (`provider/open`), so token and audio streams do not squeeze
/// through the stdio control pipe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderEndpoint {
    pub base_url: String,
    /// The one-time key the host must present to this endpoint.
    #[serde(default)]
    pub api_key: Option<String>,
}

/// What went wrong with one provider call, as the host decides what to do
/// about it: ask for a new key, start a compaction, move to a fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    /// The key is wrong, expired or lacks the permission.
    Auth,
    /// The provider is busy or the plan's limit is reached.
    RateLimited,
    /// The request does not fit the model's context window.
    ContextOverflow,
    /// The adapter does not serve what was asked of it.
    UnsupportedInput,
    /// The provider could not be reached, or took too long to answer.
    Unreachable,
    /// Anything else.
    Other,
}

/// One failed provider call: its kind, a message that never carries the key
/// or the provider's own body, and the wait it asked for when it named one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl ProviderError {
    /// A failure of `kind` with `message` and no known wait.
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_ms: None,
        }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

impl From<anyhow::Error> for ProviderError {
    /// A failure a provider could not classify is `Other`: its own message,
    /// which never carries an API key.
    fn from(error: anyhow::Error) -> Self {
        Self::new(ProviderErrorKind::Other, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn language_request_defaults() -> anyhow::Result<()> {
        let request: LanguageRequest = serde_json::from_value(json!({
            "model": "decision",
            "messages": [{ "role": "user", "parts": [{ "type": "text", "text": "hi" }] }]
        }))?;
        assert_eq!(request.priority, ModelPriority::Work);
        assert!(!request.local_only);
        assert_eq!(request.tools, Vec::new());
        assert_eq!(request.tool_choice, ToolChoice::Auto);
        assert_eq!(request.output_schema, None);
        assert_eq!(request.reasoning, ReasoningDepth::Default);
        assert_eq!(request.max_tokens, None);
        assert_eq!(request.messages[0].role, ChatRole::User);
        assert_eq!(request.messages[0].text_content(), "hi");
        Ok(())
    }

    #[test]
    fn chat_message_helpers_build_and_strip_parts() -> anyhow::Result<()> {
        let system = ChatMessage::system("be brief");
        assert_eq!(system.role, ChatRole::System);
        assert_eq!(system.text_content(), "be brief");

        let user = ChatMessage::user("hi");
        assert_eq!(user.role, ChatRole::User);

        let assistant = ChatMessage::assistant("hello");
        assert_eq!(assistant.role, ChatRole::Assistant);

        let tool = ChatMessage::tool_result("c1", "sunny", false);
        assert_eq!(tool.role, ChatRole::Tool);
        let value = serde_json::to_value(&tool)?;
        assert_eq!(value["parts"][0]["type"], json!("tool_result"));
        assert_eq!(value["parts"][0]["tool_call_id"], json!("c1"));
        assert_eq!(value["parts"][0]["is_error"], json!(false));
        assert_eq!(serde_json::from_value::<ChatMessage>(value)?, tool);

        let mut message = ChatMessage {
            role: ChatRole::Assistant,
            parts: vec![
                MessagePart::Text {
                    text: "a".to_owned(),
                    provider_data: Some(json!({"p": 1})),
                },
                MessagePart::Reasoning {
                    text: "thinking".to_owned(),
                    provider_data: Some(json!({"sig": "x"})),
                },
                MessagePart::Text {
                    text: "b".to_owned(),
                    provider_data: None,
                },
            ],
        };
        assert_eq!(message.text_content(), "ab");
        message.strip_provider_data();
        assert_eq!(
            message.parts,
            vec![
                MessagePart::Text {
                    text: "a".to_owned(),
                    provider_data: None,
                },
                MessagePart::Reasoning {
                    text: "thinking".to_owned(),
                    provider_data: None,
                },
                MessagePart::Text {
                    text: "b".to_owned(),
                    provider_data: None,
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn message_part_variants_roundtrip() -> anyhow::Result<()> {
        let parts = vec![
            MessagePart::Text {
                text: "hi".to_owned(),
                provider_data: None,
            },
            MessagePart::Image {
                media_type: "image/png".to_owned(),
                data: vec![1, 2, 3],
                provider_data: Some(json!({"mime": "image/png"})),
            },
            MessagePart::ToolCall {
                id: "c1".to_owned(),
                name: "search".to_owned(),
                arguments: json!({"q": "rust"}),
                provider_data: None,
            },
            MessagePart::ToolResult {
                tool_call_id: "c1".to_owned(),
                text: "done".to_owned(),
                is_error: true,
                blob_ids: vec![BlobId::new_uuid()],
                provider_data: None,
            },
            MessagePart::Reasoning {
                text: "hmm".to_owned(),
                provider_data: None,
            },
        ];
        for part in &parts {
            let value = serde_json::to_value(part)?;
            assert_eq!(&serde_json::from_value::<MessagePart>(value)?, part);
        }
        let text = serde_json::to_value(&parts[0])?;
        assert_eq!(text["type"], json!("text"));
        assert!(text.get("provider_data").is_none());
        let image = serde_json::to_value(&parts[1])?;
        assert_eq!(image["type"], json!("image"));
        assert_eq!(image["provider_data"]["mime"], json!("image/png"));
        Ok(())
    }

    #[test]
    fn tool_choice_and_reasoning_depth_use_snake_case() -> anyhow::Result<()> {
        assert_eq!(serde_json::to_value(ToolChoice::Auto)?, json!("auto"));
        assert_eq!(serde_json::to_value(ToolChoice::None)?, json!("none"));
        assert_eq!(
            serde_json::from_value::<ToolChoice>(json!("required"))?,
            ToolChoice::Required
        );
        assert_eq!(ToolChoice::default(), ToolChoice::Auto);

        assert_eq!(
            serde_json::to_value(ReasoningDepth::Default)?,
            json!("default")
        );
        assert_eq!(
            serde_json::to_value(ReasoningDepth::Minimal)?,
            json!("minimal")
        );
        let level = serde_json::to_value(ReasoningDepth::Level("high".to_owned()))?;
        assert_eq!(level, json!({"level": "high"}));
        assert_eq!(
            serde_json::from_value::<ReasoningDepth>(level)?,
            ReasoningDepth::Level("high".to_owned())
        );
        assert_eq!(ReasoningDepth::default(), ReasoningDepth::Default);
        Ok(())
    }

    #[test]
    fn chat_role_and_stop_reason_use_snake_case() -> anyhow::Result<()> {
        assert_eq!(serde_json::to_value(ChatRole::System)?, json!("system"));
        assert_eq!(serde_json::to_value(ChatRole::Tool)?, json!("tool"));
        assert_eq!(serde_json::to_value(StopReason::Stop)?, json!("stop"));
        assert_eq!(
            serde_json::to_value(StopReason::ToolCalls)?,
            json!("tool_calls")
        );
        assert_eq!(
            serde_json::from_value::<StopReason>(json!("length"))?,
            StopReason::Length
        );
        assert_eq!(
            serde_json::from_value::<StopReason>(json!("refused"))?,
            StopReason::Refused
        );
        Ok(())
    }

    #[test]
    fn language_delta_variants_roundtrip() -> anyhow::Result<()> {
        let deltas = vec![
            LanguageDelta::Text {
                text: "hello".to_owned(),
                provider_data: None,
            },
            LanguageDelta::Reasoning {
                text: "hmm".to_owned(),
                provider_data: Some(json!({"sig": "x"})),
            },
            LanguageDelta::ToolCall {
                call: ModelToolCall {
                    id: "c1".to_owned(),
                    name: "search".to_owned(),
                    arguments: json!({"q": "rust"}),
                    provider_data: None,
                },
            },
            LanguageDelta::Usage {
                usage: TokenUsage {
                    input_tokens: 10,
                    cached_input_tokens: 4,
                    output_tokens: 5,
                    cost_usd: None,
                    cost_is_estimate: false,
                },
            },
            LanguageDelta::Done {
                stop_reason: StopReason::Stop,
                raw_stop_reason: Some("end_turn".to_owned()),
            },
        ];
        for delta in &deltas {
            let value = serde_json::to_value(delta)?;
            assert_eq!(&serde_json::from_value::<LanguageDelta>(value)?, delta);
        }
        let text = serde_json::to_value(&deltas[0])?;
        assert_eq!(text["text"]["text"], json!("hello"));
        let done = serde_json::to_value(&deltas[4])?;
        assert_eq!(done["done"]["stop_reason"], json!("stop"));
        assert_eq!(done["done"]["raw_stop_reason"], json!("end_turn"));
        Ok(())
    }

    #[test]
    fn token_usage_defaults() -> anyhow::Result<()> {
        let usage: TokenUsage = serde_json::from_value(json!({
            "input_tokens": 1,
            "output_tokens": 2
        }))?;
        assert_eq!(usage.cached_input_tokens, 0);
        assert_eq!(usage.cost_usd, None);
        assert!(!usage.cost_is_estimate);
        Ok(())
    }

    #[test]
    fn language_response_roundtrips() -> anyhow::Result<()> {
        let response = LanguageResponse {
            parts: vec![
                MessagePart::Text {
                    text: "done".to_owned(),
                    provider_data: None,
                },
                MessagePart::ToolCall {
                    id: "c1".to_owned(),
                    name: "search".to_owned(),
                    arguments: json!({}),
                    provider_data: None,
                },
            ],
            usage: Some(TokenUsage {
                input_tokens: 3,
                cached_input_tokens: 0,
                output_tokens: 1,
                cost_usd: Some(0.01),
                cost_is_estimate: true,
            }),
            stop_reason: StopReason::ToolCalls,
            raw_stop_reason: None,
        };
        assert_eq!(response.text(), "done");
        assert_eq!(
            response.tool_calls(),
            vec![ModelToolCall {
                id: "c1".to_owned(),
                name: "search".to_owned(),
                arguments: json!({}),
                provider_data: None,
            }]
        );
        let value = serde_json::to_value(&response)?;
        assert_eq!(value["stop_reason"], json!("tool_calls"));
        assert!(value.get("raw_stop_reason").is_none());
        assert_eq!(serde_json::from_value::<LanguageResponse>(value)?, response);
        Ok(())
    }

    #[test]
    fn embedding_request_and_response_roundtrip() -> anyhow::Result<()> {
        let request: EmbeddingRequest = serde_json::from_value(json!({
            "model": "emb",
            "input": ["a", "b"],
            "purpose": "query"
        }))?;
        assert_eq!(request.purpose, EmbeddingPurpose::Query);
        assert_eq!(request.priority, ModelPriority::Work);
        assert!(!request.local_only);

        let response = EmbeddingResponse {
            vectors: vec![vec![0.1, 0.2], vec![0.3, 0.4]],
            space_id: "space-1".to_owned(),
            usage: None,
        };
        let value = serde_json::to_value(&response)?;
        assert_eq!(value["space_id"], json!("space-1"));
        assert_eq!(
            serde_json::from_value::<EmbeddingResponse>(value)?,
            response
        );
        Ok(())
    }

    #[test]
    fn stt_and_tts_roundtrip() -> anyhow::Result<()> {
        let stt_request: SttRequest = serde_json::from_value(json!({
            "model": "whisper",
            "pcm_s16le": [1, 2, 3],
            "sample_rate": 16000
        }))?;
        assert_eq!(stt_request.language, None);
        assert_eq!(stt_request.priority, ModelPriority::Work);
        let stt_response = SttResponse {
            text: "hello".to_owned(),
            duration_seconds: 1.5,
        };
        assert_eq!(
            serde_json::from_value::<SttResponse>(serde_json::to_value(&stt_response)?)?,
            stt_response
        );

        let tts_request: TtsRequest = serde_json::from_value(json!({
            "model": "voicevox",
            "text": "hello"
        }))?;
        assert_eq!(tts_request.voice_settings, Map::new());
        let tts_response = TtsResponse {
            pcm_s16le: vec![0; 8],
            sample_rate: 24_000,
            characters: 5,
        };
        assert_eq!(
            serde_json::from_value::<TtsResponse>(serde_json::to_value(&tts_response)?)?,
            tts_response
        );
        Ok(())
    }

    #[test]
    fn provider_types_roundtrip() -> anyhow::Result<()> {
        let connection: ProviderConnectionConfig = serde_json::from_value(json!({
            "connection_id": "ene-local",
            "adapter": "llama.cpp",
            "settings": { "gpu_layers": 20 }
        }))?;
        assert_eq!(connection.endpoint, None);
        assert_eq!(connection.api_key, None);
        assert_eq!(connection.settings["gpu_layers"], json!(20));

        let model = ProviderModelInfo {
            id: "qwen-3".to_owned(),
            label: "Qwen 3".to_owned(),
            modalities: vec![Modality::Language],
            context_length: Some(32_768),
            max_output_tokens: None,
            supports_images: false,
            supports_tools: true,
        };
        let value = serde_json::to_value(&model)?;
        assert_eq!(value["modalities"], json!(["language"]));
        assert_eq!(serde_json::from_value::<ProviderModelInfo>(value)?, model);

        let endpoint = ProviderEndpoint {
            base_url: "http://127.0.0.1:43117".to_owned(),
            api_key: Some("one-time".to_owned()),
        };
        assert_eq!(
            serde_json::from_value::<ProviderEndpoint>(serde_json::to_value(&endpoint)?)?,
            endpoint
        );
        Ok(())
    }
}
