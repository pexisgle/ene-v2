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

use crate::rpc::{BinaryReceiver, RpcError};
pub use bytes::Bytes;
use ene_domain::id::{BlobId, CompanionId, ConnectionId};
pub use ene_domain::types::ProviderModelInfo;
use ene_domain::types::{EmbeddingPurpose, ModelPriority, ToolDef};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use rig_core::completion::message::{
    AssistantContent, AssistantMessage, CallId, DocumentSourceKind, ImageMediaType, MimeType,
    ToolCall, ToolChoice, ToolName, ToolResult, ToolResultContent, UserContent,
};
pub use rig_core::completion::{Effort, FinishReason, Message, ToolDefinition, Usage};
pub use rig_core::streaming::StreamEvent;

/// The scheme a message names one of the host's blobs with: the only way a
/// binary travels, so a turn records a reference and the bytes stay where the
/// host keeps them.
const BLOB_URL_PREFIX: &str = "ene-blob:";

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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// Only when the provider returned a per-call cost or the person gave a
    /// unit price.
    pub cost_usd: Option<f64>,
    /// Whether `cost_usd` is an estimate rather than a billed amount.
    pub cost_is_estimate: bool,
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
    pub tools: Vec<ToolDef>,
    pub tool_choice: ToolChoice,
    /// The JSON Schema the answer must match, when one is set.
    pub output_schema: Option<Value>,
    /// How deep the model should reason; `None` leaves the provider default.
    pub reasoning: Option<Effort>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub priority: ModelPriority,
    /// Use only local connections; never fail over to a cloud model.
    pub local_only: bool,
    /// Index of the last stable message in `messages` before per-turn dynamic
    /// context, so providers with explicit cache markers (e.g. Anthropic) can
    /// mark the prefix boundary.
    pub cache_prefix_end: Option<usize>,
    /// The companion the call is made for, so its own model overrides apply;
    /// a provider ignores it.
    pub companion_id: Option<CompanionId>,
}

/// The collected answer of a language call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LanguageResponse {
    /// The turn as the provider produced it, ready to replay as a `Message`.
    pub message: AssistantMessage,
    pub usage: Option<TokenUsage>,
    pub finish_reason: Option<FinishReason>,
}

impl LanguageResponse {
    /// The answer text, its text blocks concatenated.
    pub fn text(&self) -> String {
        self.message.text()
    }

    /// The tool calls the model asked for, in order.
    pub fn tool_calls(&self) -> Vec<&ToolCall> {
        self.message.tool_calls().collect()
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingRequest {
    pub model: String,
    pub input: Vec<String>,
    pub purpose: EmbeddingPurpose,
    pub priority: ModelPriority,
    pub local_only: bool,
}

/// The answer of an embedding call. `space_id` identifies the vector space
/// (connection, model, settings, preprocessing version) the vectors live in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingResponse {
    pub vectors: Vec<Vec<f32>>,
    pub space_id: String,
    pub usage: Option<TokenUsage>,
}

/// One speech-to-text call over 16 kHz mono PCM.
///
/// The PCM travels as a [`BinaryReceiver`] rather than inside this request, so a
/// multi-megabyte recording crosses the plugin link in chunks instead of as one
/// item; [`SttRequest::into_parts`] hands the call both halves.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SttRequest {
    pub model: String,
    pub pcm_s16le: Bytes,
    pub sample_rate: u32,
    pub language: Option<String>,
    pub priority: ModelPriority,
}

impl SttRequest {
    /// The parameters the call carries, and the PCM it streams.
    pub fn into_parts(self) -> (SttMeta, Bytes) {
        (
            SttMeta {
                model: self.model,
                sample_rate: self.sample_rate,
                language: self.language,
                priority: self.priority,
            },
            self.pcm_s16le,
        )
    }
}

/// What one speech-to-text call asks for, without the audio: the model, how the
/// audio was recorded, and how urgent the answer is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SttMeta {
    pub model: String,
    pub sample_rate: u32,
    pub language: Option<String>,
    pub priority: ModelPriority,
}

/// The answer of a speech-to-text call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SttResponse {
    pub text: String,
    pub duration_seconds: f64,
}

/// One text-to-speech call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TtsRequest {
    pub model: String,
    pub text: String,
    /// Provider-specific voice settings (speaker, speed, style tags).
    pub voice_settings: Map<String, Value>,
    pub priority: ModelPriority,
}

/// The answer of a text-to-speech call: 24 kHz mono PCM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TtsResponse {
    pub pcm_s16le: Bytes,
    pub sample_rate: u32,
    pub characters: u64,
}

/// The answer of a text-to-speech call as the provider hands it over: the audio
/// still streaming, rather than one buffer against `remoc`'s item ceiling.
///
/// [`TtsAudio::into_response`] reads it into the [`TtsResponse`] the rest of the
/// host works with, under the ceiling the caller names.
#[derive(Debug, Serialize, Deserialize)]
pub struct TtsAudio {
    pub pcm_s16le: BinaryReceiver,
    pub sample_rate: u32,
    pub characters: u64,
}

impl TtsAudio {
    /// Reads the audio and answers the response the host plays.
    ///
    /// `max_bytes` bounds what the host holds: a provider that streams more than
    /// it may answer with is refused instead of buffered.
    pub async fn into_response(self, max_bytes: usize) -> Result<TtsResponse, RpcError> {
        Ok(TtsResponse {
            pcm_s16le: crate::rpc::recv_bytes(self.pcm_s16le, max_bytes).await?,
            sample_rate: self.sample_rate,
            characters: self.characters,
        })
    }
}

/// How the host reaches one provider connection. The API key is filled in
/// by the host at call time and is never stored in a plugin's own state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderConnectionConfig {
    pub connection_id: ConnectionId,
    /// The provider type id the plugin declared in `providers`.
    pub adapter: String,
    pub endpoint: Option<String>,
    pub api_key: Option<String>,
    pub settings: Map<String, Value>,
}

/// What went wrong with one provider call, as the host decides what to do
/// about it: ask for a new key, start a compaction, move to a fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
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
    fn a_blob_reference_names_the_blob_and_carries_no_bytes() -> anyhow::Result<()> {
        let blob_id = BlobId::new_uuid();
        let part = blob_reference(&blob_id);
        assert_eq!(blob_reference_id(&part).as_ref(), Some(&blob_id));
        let value = serde_json::to_value(&part)?;
        assert_eq!(value["data"]["type"], json!("url"));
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
    fn an_answer_reads_as_json_however_it_is_wrapped() -> anyhow::Result<()> {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Screening {
            allow: bool,
            reason: String,
        }

        let answering = |text: &str| LanguageResponse {
            message: AssistantMessage::new(vec![AssistantContent::text(text)]),
            usage: None,
            finish_reason: None,
        };
        for (answer, allow, reason) in [
            (r#"{"allow":true,"reason":"read only"}"#, true, "read only"),
            (
                "```json\n{\"allow\":false,\"reason\":\"外部送信です\"}\n```",
                false,
                "外部送信です",
            ),
            (
                "I checked the call first.\n{\"allow\":true,\"reason\":\"ok\"}\nThat is all.",
                true,
                "ok",
            ),
            // A `}` inside a string never ends the object.
            (
                r#"{"allow":true,"reason":"a } brace and an escaped \" quote { too"}"#,
                true,
                r#"a } brace and an escaped " quote { too"#,
            ),
        ] {
            assert_eq!(
                answering(answer).json::<Screening>()?,
                Screening {
                    allow,
                    reason: reason.to_owned()
                },
                "{answer}"
            );
        }

        // Nothing parseable: the answer text never reaches the error.
        for answer in [
            "I would allow this call, I think.",
            r#"{"verdict":"allow"}"#,
        ] {
            let error = answering(answer)
                .json::<Screening>()
                .expect_err("not a screening");
            assert!(
                !error.to_string().contains("allow"),
                "the diagnostic carries no answer text: {error}"
            );
        }
        Ok(())
    }
}
