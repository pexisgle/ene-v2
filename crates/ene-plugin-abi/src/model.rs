//! The model invocation DTOs shared by the kernel and the provider plugins:
//! the four basic modalities (language, embedding, STT, TTS) plus the
//! connection and model description types a provider plugin answers with.
//!
//! The language modality speaks `rig-core`'s own message, tool and streaming
//! types ([`Message`], [`AssistantMessage`], [`ToolChoice`], [`Effort`],
//! [`FinishReason`], [`Usage`], [`StreamEvent`]) instead of a second
//! serialization layer of our own, so a turn keeps its reasoning signatures,
//! its provider `native` items and its
//! [`origin`](AssistantMessage::origin) as the provider produced them, and
//! replays them losslessly ([models](docs/design/models.md) 7).
//!
//! API keys never travel inside these requests; the host keeps them.

use ene_domain::id::{BlobId, CompanionId, ConnectionId};
use ene_domain::types::{EmbeddingPurpose, Modality, ModelPriority, ToolDef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use rig_core::completion::message::{
    AssistantContent, AssistantMessage, CallId, DocumentSourceKind, ImageMediaType, MimeType,
    ToolCall, ToolChoice, ToolName, ToolResult, ToolResultContent, UserContent,
};
pub use rig_core::completion::{Effort, FinishReason, Message, ToolDefinition, Usage};
pub use rig_core::streaming::StreamEvent;

/// The priority a model call gets when the request does not declare one:
/// ordinary work, yielding to interactive calls.
pub fn default_model_priority() -> ModelPriority {
    ModelPriority::Work
}

/// The scheme a message names one of the host's blobs with: the only way a
/// binary travels, so a turn records a reference and the bytes stay where the
/// host keeps them.
pub const BLOB_URL_PREFIX: &str = "ene-blob:";

/// One image as the model reads it: a reference to the host's blob, never its
/// bytes. The recorded step and the message sent for the same turn are then the
/// same, and the model router puts the bytes in right before the call.
pub fn blob_reference(blob_id: &BlobId) -> UserContent {
    UserContent::image_url(format!("{BLOB_URL_PREFIX}{blob_id}"), None, None)
}

/// The blob one content part names, when it names one.
pub fn blob_reference_id(content: &UserContent) -> Option<BlobId> {
    let UserContent::Image(image) = content else {
        return None;
    };
    let DocumentSourceKind::Url(url) = &image.data else {
        return None;
    };
    let id = url.strip_prefix(BLOB_URL_PREFIX)?;
    (!id.is_empty()).then(|| BlobId::from(id))
}

/// The media type an image's declared type names, when this build knows it. An
/// unknown one leaves the type unset, for the provider to sniff.
pub fn image_media_type(media_type: &str) -> Option<ImageMediaType> {
    ImageMediaType::from_mime_type(media_type)
}

/// What one model call consumed. Absent numbers stay absent: the host
/// counts them as unknown rather than guessing. `cost_usd` is only set when
/// the provider returned a per-call cost or the person gave a unit price.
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

/// The text of an [`AssistantMessage`], its text blocks concatenated.
pub fn assistant_text(message: &AssistantMessage) -> String {
    message.text()
}

/// The tool calls of an [`AssistantMessage`], in the order it produced them.
pub fn assistant_tool_calls(message: &AssistantMessage) -> Vec<&ToolCall> {
    message.tool_calls().collect()
}

/// Whether an [`AssistantMessage`] shows reasoning: the text the model
/// thought, whose signature stays in the block's `native` item.
pub fn assistant_has_reasoning(message: &AssistantMessage) -> bool {
    message
        .content
        .iter()
        .any(|content| matches!(content, AssistantContent::Reasoning(_)))
}

/// One language model call. `model` names the model; the kernel resolves a
/// declared slot ([`model_slots`](crate::descriptor::ModelSlotDecl)) to a
/// connection and a real model before a provider sees the request.
///
/// The message list is `rig-core`'s own, so a past turn is sent back exactly
/// as the provider produced it: reasoning, signatures and `native` items
/// included.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LanguageRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolDef>,
    #[serde(default)]
    pub tool_choice: ToolChoice,
    /// The JSON Schema the answer must match, when one is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// How deep the model should reason; `None` leaves the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Effort>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default = "default_model_priority")]
    pub priority: ModelPriority,
    /// Use only local connections; never fail over to a cloud model.
    #[serde(default)]
    pub local_only: bool,
    /// Index of the last stable message in `messages` before per-turn dynamic
    /// context, so providers with explicit cache markers (e.g. Anthropic) can
    /// mark the prefix boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_prefix_end: Option<usize>,
    /// The companion the call is made for, so its own model overrides apply;
    /// a provider ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
}

/// One streamed piece of a language answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LanguageDelta {
    /// Answer text, appended as it arrives.
    Text { text: String },
    /// Reasoning text, appended as it arrives. Its signature stays in the
    /// collected turn's `native` item.
    Reasoning { text: String },
    /// One tool call the model finished writing.
    ToolCall { call: ToolCall },
    /// What the call has used so far.
    Usage { usage: TokenUsage },
    /// The answer ended.
    Done {
        finish_reason: Option<FinishReason>,
        /// The provider's own end reason, when it gave one.
        raw_finish_reason: Option<String>,
    },
}

/// The collected answer of a language call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LanguageResponse {
    /// The turn as the provider produced it, ready to replay as a `Message`.
    pub message: AssistantMessage,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub finish_reason: Option<FinishReason>,
    /// The provider's own end reason, when it gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_finish_reason: Option<String>,
}

impl LanguageResponse {
    /// The answer text, its text blocks concatenated.
    pub fn text(&self) -> String {
        assistant_text(&self.message)
    }

    /// The tool calls the model asked for, in order.
    pub fn tool_calls(&self) -> Vec<&ToolCall> {
        assistant_tool_calls(&self.message)
    }

    /// Whether the model showed reasoning, which the next call may replay.
    pub fn has_reasoning(&self) -> bool {
        assistant_has_reasoning(&self.message)
    }

    /// The answer text parsed as JSON, for a call that asked for a schema.
    ///
    /// The whole trimmed answer is tried first; when that is not JSON on its
    /// own, the first balanced top-level `{...}` object inside it is, which is
    /// also what a JSON code fence and a sentence around the object leave
    /// behind. The error never carries the answer text: what a model was asked
    /// about stays out of diagnostics.
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> anyhow::Result<T> {
        let text = self.text();
        let trimmed = text.trim();
        if let Ok(value) = serde_json::from_str(trimmed) {
            return Ok(value);
        }
        let object = first_balanced_object(trimmed)
            .ok_or_else(|| anyhow::anyhow!("the model's answer holds no JSON object to read"))?;
        serde_json::from_str(object)
            .map_err(|_| anyhow::anyhow!("the model's answer is not the JSON the call asked for"))
    }
}

/// The first balanced top-level `{...}` in `text`, with the braces inside a
/// string not counted: an escaped character never closes one either.
fn first_balanced_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in text.bytes().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            // The scan starts at an opening brace, so this never underflows.
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return text.get(start..=offset);
                }
            }
            _ => {}
        }
    }
    None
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
    use rig_core::completion::message::ToolFunction;
    use serde_json::json;

    /// One tool call as a provider returns it.
    fn tool_call() -> anyhow::Result<ToolCall> {
        Ok(ToolCall::new(
            CallId::from_wire("call-1"),
            ToolFunction::new(ToolName::try_from("search")?, json!({"q": "rust"})),
        ))
    }

    /// The turn a provider returns: text, a tool call, and reasoning whose
    /// signature lives in the `native` item.
    fn assistant_turn() -> anyhow::Result<AssistantMessage> {
        Ok(AssistantMessage::new(vec![
            AssistantContent::reasoning("think first")
                .with_native(json!({"type": "reasoning", "signature": "sig-1"})),
            AssistantContent::text("hello"),
            AssistantContent::ToolCall(tool_call()?),
        ]))
    }

    #[test]
    fn language_request_defaults() -> anyhow::Result<()> {
        let request: LanguageRequest = serde_json::from_value(json!({
            "model": "decision",
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": [{ "type": "text", "text": "hi" }] }
            ]
        }))?;
        assert_eq!(request.priority, ModelPriority::Work);
        assert!(!request.local_only);
        assert_eq!(request.tools, Vec::new());
        assert_eq!(request.tool_choice, ToolChoice::Auto);
        assert_eq!(request.output_schema, None);
        assert_eq!(request.reasoning, None);
        assert_eq!(request.max_tokens, None);
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0], Message::system("be brief"));
        assert_eq!(request.messages[1], Message::user("hi"));
        Ok(())
    }

    #[test]
    fn language_request_keeps_reasoning_effort_and_tool_choice() -> anyhow::Result<()> {
        let request = LanguageRequest {
            model: "decision".to_owned(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            tool_choice: ToolChoice::None,
            output_schema: None,
            reasoning: Some(Effort::Minimal),
            max_tokens: Some(512),
            temperature: Some(0.2),
            priority: ModelPriority::Background,
            local_only: true,
            cache_prefix_end: Some(0),
            companion_id: Some(CompanionId::from("ene")),
        };
        let value = serde_json::to_value(&request)?;
        assert_eq!(value["reasoning"], json!("minimal"));
        assert_eq!(value["tool_choice"], json!("none"));
        assert_eq!(value["priority"], json!("background"));
        assert_eq!(value["cache_prefix_end"], json!(0));
        assert_eq!(value["companion_id"], json!("ene"));
        assert_eq!(serde_json::from_value::<LanguageRequest>(value)?, request);
        Ok(())
    }

    /// A past turn is sent back exactly as the provider produced it: the
    /// reasoning signature in `native`, and who produced the turn.
    #[test]
    fn assistant_message_roundtrip_keeps_native_items_and_origin() -> anyhow::Result<()> {
        let message = assistant_turn()?.with_origin(rig_core::completion::message::Origin::new(
            "anthropic-messages",
            "anthropic",
            "claude-sonnet",
        ));
        let value = serde_json::to_value(&message)?;
        let decoded: AssistantMessage = serde_json::from_value(value)?;
        assert_eq!(decoded, message, "the turn survives serde unchanged");
        assert_eq!(decoded.origin, message.origin, "who produced it is kept");

        let AssistantContent::Reasoning(reasoning) = &decoded.content[0] else {
            anyhow::bail!("the reasoning block is gone");
        };
        let native = reasoning.native.as_ref().expect("the signature is kept");
        assert_eq!(native.item["signature"], json!("sig-1"));
        assert_eq!(assistant_text(&decoded), "hello", "the text blocks concat");
        assert_eq!(
            assistant_tool_calls(&decoded)
                .iter()
                .map(|call| call.function.name.as_str().to_owned())
                .collect::<Vec<_>>(),
            vec!["search".to_owned()]
        );
        assert!(assistant_has_reasoning(&decoded));
        Ok(())
    }

    #[test]
    fn language_response_helpers_read_the_turn() -> anyhow::Result<()> {
        let response = LanguageResponse {
            message: assistant_turn()?,
            usage: Some(TokenUsage {
                input_tokens: 3,
                cached_input_tokens: 0,
                output_tokens: 1,
                cost_usd: Some(0.01),
                cost_is_estimate: true,
            }),
            finish_reason: Some(FinishReason::ToolCalls),
            raw_finish_reason: None,
        };
        assert_eq!(response.text(), "hello");
        assert_eq!(
            response
                .tool_calls()
                .iter()
                .map(|call| call.function.name.clone())
                .collect::<Vec<_>>(),
            vec![ToolName::try_from("search")?]
        );
        assert!(response.has_reasoning());

        let value = serde_json::to_value(&response)?;
        assert_eq!(value["finish_reason"], json!("tool_calls"));
        assert!(value.get("raw_finish_reason").is_none());
        assert_eq!(serde_json::from_value::<LanguageResponse>(value)?, response);

        let plain = LanguageResponse {
            message: AssistantMessage::new(vec![AssistantContent::text("done")]),
            usage: None,
            finish_reason: None,
            raw_finish_reason: None,
        };
        assert!(!plain.has_reasoning());
        assert_eq!(plain.tool_calls().len(), 0);
        Ok(())
    }

    #[test]
    fn language_delta_variants_roundtrip() -> anyhow::Result<()> {
        let deltas = vec![
            LanguageDelta::Text {
                text: "hello".to_owned(),
            },
            LanguageDelta::Reasoning {
                text: "hmm".to_owned(),
            },
            LanguageDelta::ToolCall { call: tool_call()? },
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
                finish_reason: Some(FinishReason::Stop),
                raw_finish_reason: Some("end_turn".to_owned()),
            },
        ];
        for delta in &deltas {
            let value = serde_json::to_value(delta)?;
            assert_eq!(&serde_json::from_value::<LanguageDelta>(value)?, delta);
        }
        let text = serde_json::to_value(&deltas[0])?;
        assert_eq!(text["type"], json!("text"));
        assert_eq!(text["text"], json!("hello"));
        let call = serde_json::to_value(&deltas[2])?;
        assert_eq!(call["type"], json!("tool_call"));
        assert_eq!(call["call"]["function"]["name"], json!("search"));
        let done = serde_json::to_value(&deltas[4])?;
        assert_eq!(done["type"], json!("done"));
        assert_eq!(done["finish_reason"], json!("stop"));
        assert_eq!(done["raw_finish_reason"], json!("end_turn"));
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
    fn a_blob_reference_names_the_blob_and_carries_no_bytes() -> anyhow::Result<()> {
        let blob_id = BlobId::new_uuid();
        let part = blob_reference(&blob_id);
        assert_eq!(blob_reference_id(&part).as_ref(), Some(&blob_id));
        let value = serde_json::to_value(&part)?;
        assert_eq!(value["data"]["type"], json!("url"));
        assert!(
            value.to_string().len() < 200,
            "a reference stays small: {value}"
        );
        assert_eq!(
            blob_reference_id(&UserContent::image_raw(vec![1, 2, 3], None, None)),
            None,
            "an image that carries its own bytes names no blob"
        );
        assert_eq!(blob_reference_id(&UserContent::text("hi")), None);
        assert_eq!(image_media_type("image/svg+xml"), Some(ImageMediaType::SVG));
        assert_eq!(image_media_type("image/tiff"), None);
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
        Ok(())
    }

    #[test]
    fn provider_errors_carry_their_kind() -> anyhow::Result<()> {
        let error = ProviderError::new(ProviderErrorKind::RateLimited, "slow down");
        let value = serde_json::to_value(&error)?;
        assert_eq!(value["kind"], json!("rate_limited"));
        assert!(value.get("retry_after_ms").is_none());
        assert_eq!(serde_json::from_value::<ProviderError>(value)?, error);
        assert_eq!(
            ProviderError::from(anyhow::anyhow!("boom")).kind,
            ProviderErrorKind::Other
        );
        Ok(())
    }

    /// One answer that says `text`, as a provider would return it.
    fn answering(text: &str) -> LanguageResponse {
        LanguageResponse {
            message: AssistantMessage::new(vec![AssistantContent::text(text)]),
            usage: None,
            finish_reason: None,
            raw_finish_reason: None,
        }
    }

    #[test]
    fn an_answer_reads_as_json_however_it_is_wrapped() -> anyhow::Result<()> {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Screening {
            allow: bool,
            reason: String,
        }

        // Plain: the whole answer is the object.
        let plain = answering(r#"{"allow":true,"reason":"read only"}"#);
        assert_eq!(
            plain.json::<Screening>()?,
            Screening {
                allow: true,
                reason: "read only".to_owned(),
            }
        );

        // Fenced: the object sits inside a JSON code fence.
        let fenced = answering("```json\n{\"allow\":false,\"reason\":\"外部送信です\"}\n```");
        assert_eq!(
            fenced.json::<Screening>()?,
            Screening {
                allow: false,
                reason: "外部送信です".to_owned(),
            }
        );

        // Prose around: a sentence, the object, and more words after it.
        let prose = answering(
            "I checked the call first.\n{\"allow\":true,\"reason\":\"ok\"}\nThat is all.",
        );
        assert_eq!(
            prose.json::<Screening>()?,
            Screening {
                allow: true,
                reason: "ok".to_owned(),
            }
        );

        // Braces inside strings: a `}` never ends the object, and an escaped
        // quote neither ends the string.
        let braces =
            answering(r#"{"allow":true,"reason":"a } brace and an escaped \" quote { too"}"#);
        assert_eq!(
            braces.json::<Screening>()?.reason,
            r#"a } brace and an escaped " quote { too"#
        );

        // Nothing parseable: the answer text never reaches the error.
        let prose_only = answering("I would allow this call, I think.");
        let error = prose_only
            .json::<Screening>()
            .expect_err("prose is not JSON");
        assert!(
            !error.to_string().contains("allow this call"),
            "the diagnostic carries no answer text: {error}"
        );
        let wrong_shape = answering(r#"{"verdict":"allow"}"#);
        let error = wrong_shape
            .json::<Screening>()
            .expect_err("another shape is not this one");
        assert!(
            !error.to_string().contains("verdict"),
            "the diagnostic carries no answer text: {error}"
        );
        Ok(())
    }
}
