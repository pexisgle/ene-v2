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

/// One tool call a model asked for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// One message of a language request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub text: String,
    /// Image / audio attachments of this message.
    #[serde(default)]
    pub blob_ids: Vec<BlobId>,
    /// Tool calls an assistant message made.
    #[serde(default)]
    pub tool_calls: Vec<ModelToolCall>,
    /// The tool call a `tool` message answers.
    #[serde(default)]
    pub tool_call_id: Option<String>,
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
    EndTurn,
    ToolUse,
    MaxTokens,
    Cancelled,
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
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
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
    Text { text: String },
    ToolCall { call: ModelToolCall },
    Usage { usage: TokenUsage },
    Done { stop_reason: StopReason },
}

/// The collected answer of a language call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LanguageResponse {
    pub text: String,
    #[serde(default)]
    pub tool_calls: Vec<ModelToolCall>,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    pub stop_reason: StopReason,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn language_request_defaults() -> anyhow::Result<()> {
        let request: LanguageRequest = serde_json::from_value(json!({
            "model": "decision",
            "messages": [{ "role": "user", "text": "hi" }]
        }))?;
        assert_eq!(request.priority, ModelPriority::Work);
        assert!(!request.local_only);
        assert_eq!(request.tools, Vec::new());
        assert_eq!(request.max_tokens, None);
        assert_eq!(request.messages[0].role, ChatRole::User);
        assert_eq!(request.messages[0].blob_ids, Vec::new());
        assert_eq!(request.messages[0].tool_call_id, None);
        Ok(())
    }

    #[test]
    fn chat_role_and_stop_reason_use_snake_case() -> anyhow::Result<()> {
        assert_eq!(serde_json::to_value(ChatRole::System)?, json!("system"));
        assert_eq!(serde_json::to_value(ChatRole::Tool)?, json!("tool"));
        assert_eq!(
            serde_json::to_value(StopReason::EndTurn)?,
            json!("end_turn")
        );
        assert_eq!(
            serde_json::from_value::<StopReason>(json!("tool_use"))?,
            StopReason::ToolUse
        );
        Ok(())
    }

    #[test]
    fn language_delta_variants_roundtrip() -> anyhow::Result<()> {
        let deltas = vec![
            LanguageDelta::Text {
                text: "hello".to_owned(),
            },
            LanguageDelta::ToolCall {
                call: ModelToolCall {
                    id: "c1".to_owned(),
                    name: "search".to_owned(),
                    arguments: json!({"q": "rust"}),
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
                stop_reason: StopReason::EndTurn,
            },
        ];
        for delta in &deltas {
            let value = serde_json::to_value(delta)?;
            assert_eq!(&serde_json::from_value::<LanguageDelta>(value)?, delta);
        }
        let text = serde_json::to_value(&deltas[0])?;
        assert_eq!(text["text"]["text"], json!("hello"));
        let done = serde_json::to_value(&deltas[3])?;
        assert_eq!(done["done"]["stop_reason"], json!("end_turn"));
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
            text: "done".to_owned(),
            tool_calls: vec![ModelToolCall {
                id: "c1".to_owned(),
                name: "search".to_owned(),
                arguments: json!({}),
            }],
            usage: Some(TokenUsage {
                input_tokens: 3,
                cached_input_tokens: 0,
                output_tokens: 1,
                cost_usd: Some(0.01),
                cost_is_estimate: true,
            }),
            stop_reason: StopReason::ToolUse,
        };
        let value = serde_json::to_value(&response)?;
        assert_eq!(value["stop_reason"], json!("tool_use"));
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
