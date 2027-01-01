//! The input and output types of every standard hook. Each hook is a typed
//! method of [`crate::host::Extension`], so a hook cannot answer another hook's
//! output. The safety invariants (veto, fail-closed, frozen calls) are enforced
//! by the kernel over these types; see `docs/design/plugins.md` 3.

use ene_domain::id::{BlobId, CompanionId, MessageId};
use ene_domain::safety::{
    Answerer, ApprovalAnswer, FrozenCall, InteractionChoice, Stimulus, StimulusPatch,
    ToolApprovalContext,
};
use ene_domain::types::{LocalizedText, SpeakerKind, ToolDef};
use serde::{Deserialize, Serialize};

/// The input of an `on_stimulus` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OnStimulusInput {
    pub stimulus: Stimulus,
}

/// What an `on_stimulus` hook may answer. `Mutate` may only mask or annotate
/// the payload: the kind, source and urgency of a stimulus cannot be forged
/// or raised ([`StimulusPatch`] has no field for them).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OnStimulusOutput {
    Continue,
    Mutate { patch: StimulusPatch },
    Drop,
}

/// The input of a `before_turn` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeforeTurnInput {
    pub companion_id: CompanionId,
    /// Whether the prompt is built for a work session rather than the head.
    pub is_work_session: bool,
    pub user_text: Option<String>,
    pub recent_summary: Option<String>,
    /// What woke the companion, when it was not the person: a schedule, an
    /// observation, a work run. Recall reads it; it is never the person's words.
    pub stimulus_text: Option<String>,
    /// The workspace paths and node ids this work session acts on, so a
    /// contribution can be about what the session is working with.
    pub context_scopes: Vec<String>,
}

/// The only two slots a `before_turn` hook may write into. Contributions are
/// joined deterministically by plugin id so the prompt prefix cache holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptContribution {
    /// Static head, cached across sessions (after `Profile`).
    pub static_prefix: Option<String>,
    /// Per-turn tail, never saved to the conversation log.
    pub dynamic_tail: Option<String>,
}

/// The input of a `before_tool` hook: the frozen call plus the read-only
/// approval context of the work session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeforeToolInput {
    pub call: FrozenCall,
    pub context: ToolApprovalContext,
}

/// What a `before_tool` hook may answer. The kernel takes the strictest verdict
/// of the whole chain (`Allow` < `Ask` < `Deny`), so one `Deny` is final.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum BeforeToolVerdict {
    Allow,
    Ask(AskRequest),
    Deny { reason: String },
}

/// One confirmation a `before_tool` hook asks for. The kernel builds the card,
/// saves it and resumes the call; the hook only says what to ask and of whom.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AskRequest {
    pub reason: LocalizedText,
    pub answerer: Answerer,
    /// The wider scopes this hook offers to allow at once, usually empty.
    pub choices: Vec<InteractionChoice>,
}

/// How a tool call ended. `Denied` and `Cancelled` mean it never ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Succeeded,
    Failed,
    Denied,
    Cancelled,
}

/// The input of an `after_tool` hook (notification only, no output).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AfterToolInput {
    pub call: FrozenCall,
    pub outcome: ToolOutcome,
    pub duration_ms: u64,
    pub summary: Option<String>,
    /// The definition of the tool that ran, as the head was shown it; `None`
    /// when the caller does not know it.
    pub tool: Option<ToolDef>,
    /// Who answered the confirmation this call waited on, when it waited on
    /// one, so a hook can save the permission the person gave.
    pub answer: Option<ApprovalAnswer>,
}

/// One message of the raw log fragment an `on_compact` hook receives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactMessage {
    pub id: MessageId,
    pub speaker_kind: SpeakerKind,
    pub speaker_name: String,
    pub text: String,
    /// An ISO 8601 timestamp.
    pub created_at: String,
}

/// The input of an `on_compact` hook, fired in parallel with the core
/// summary over the same message range.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OnCompactInput {
    pub companion_id: CompanionId,
    pub start_message_id: MessageId,
    pub end_message_id: MessageId,
    pub messages: Vec<CompactMessage>,
}

/// How much history an erase removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EraseScope {
    /// A history erase: only conversation-derived data goes.
    Conversation,
    /// A plugin data reset (`DELETE /v1/plugins/{id}/data`): everything goes.
    All,
}

/// The input of an `on_history_erased` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OnHistoryErasedInput {
    pub scope: EraseScope,
    /// Set when only one companion's data was reset.
    pub companion_id: Option<CompanionId>,
}

/// The input of an `on_companion_deleted` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OnCompanionDeletedInput {
    pub companion_id: CompanionId,
}

/// The result of one tool run, returned to the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCallOutput {
    pub text: String,
    pub is_error: bool,
    pub blob_ids: Vec<BlobId>,
}
