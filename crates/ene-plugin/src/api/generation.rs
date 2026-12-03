//! A single LLM turn. The host owns tool execution, history and cancellation.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Inputs for a provider that owns its request format.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GenerationRequest {
    /// Selected connection and non-secret options.
    pub endpoint: String,
    /// Manifest defaults merged with connection settings.
    pub options: Value,
    /// Model selected for this operation.
    pub model: String,
    /// Ordered history including the latest input and any tool results.
    pub messages: Vec<GenerationMessage>,
    /// Tools offered for this turn. Calls are proposals to the host.
    pub tools: Vec<GenerationTool>,
    /// Maximum output token count, when configured.
    pub max_tokens: Option<u64>,
}

/// One conversation message.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum GenerationMessage {
    /// Host instructions or conversation summary.
    System {
        /// Instruction text.
        text: String,
    },
    /// User input or the result of tools the assistant requested.
    User {
        /// Ordered parts.
        content: Vec<GenerationPart>,
    },
    /// Previous model output.
    Assistant {
        /// Ordered parts.
        content: Vec<GenerationPart>,
        /// Opaque continuation state returned by this provider for this turn.
        context: Option<Value>,
    },
}

/// Text, image or tool information passed to a provider.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GenerationPart {
    /// Literal text.
    Text {
        /// Text content.
        text: String,
    },
    /// Inline image bytes.
    Image {
        /// MIME type of the image.
        media_type: String,
        /// Base64 encoded bytes.
        data: String,
    },
    /// Structured tool output.
    Json {
        /// Result value.
        value: Value,
    },
    /// A previous tool request.
    ToolCall {
        /// Stable call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// Complete, validated JSON object.
        arguments: Map<String, Value>,
    },
    /// Result answering one call.
    ToolResult {
        /// ID of that call.
        id: String,
        /// Name of that tool.
        name: String,
        /// Whether the operation failed.
        is_error: bool,
        /// Result parts (text, image or structured JSON).
        content: Vec<GenerationPart>,
    },
}

/// A callable tool's model-visible fields.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GenerationTool {
    /// Registered tool name.
    pub name: String,
    /// Description for the model.
    pub description: String,
    /// JSON schema for the argument object.
    pub parameters: Value,
}

/// Why a successful response stopped. A provider failure is a guest error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationStop {
    /// Normal end of text.
    Stop,
    /// The model reached its output budget.
    Length,
    /// The model is waiting for tool results.
    ToolCalls,
}

/// Optional usage counters reported by the provider.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct GenerationUsage {
    /// Input tokens.
    pub input_tokens: Option<u64>,
    /// Output tokens.
    pub output_tokens: Option<u64>,
    /// Input plus output tokens.
    pub total_tokens: Option<u64>,
}

/// Incremental normalized generation output; end every successful call with Finish.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum GenerationEvent {
    /// One new fragment of visible text.
    Text {
        /// Incremental text.
        text: String,
    },
    /// One fragment of a tool call. Set the name when introducing a new ID.
    ToolArguments {
        /// Unique identifier within this turn.
        id: String,
        /// Tool name on the first fragment.
        #[serde(default)]
        name: Option<String>,
        /// Incremental JSON, concatenated by ID and decoded only after success.
        fragment: String,
    },
    /// Marks a complete turn; only then may its proposed calls be acted on.
    Finish {
        /// Reason the provider stopped.
        reason: GenerationStop,
        /// Token counts when reported.
        #[serde(default)]
        usage: GenerationUsage,
        /// Opaque value echoed on the resulting assistant message of a later request.
        #[serde(default)]
        context: Option<Value>,
    },
}

impl GenerationEvent {
    /// A normal stop with no usage or continuation data.
    pub fn stop() -> Self {
        Self::Finish {
            reason: GenerationStop::Stop,
            usage: GenerationUsage::default(),
            context: None,
        }
    }
    /// Emit this event to the host that owns the current turn.
    #[cfg(target_family = "wasm")]
    pub fn emit(self) -> Result<(), crate::Failure> {
        crate::emit(crate::Event::Generation { event: self })
    }
}
