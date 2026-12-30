//! The input and output types of every standard hook. Each hook is a typed
//! method of [`crate::host::Extension`], so a hook cannot answer another hook's
//! output. The safety invariants (veto, fail-closed, frozen calls) are enforced
//! by the kernel over these types; see `docs/design/plugins.md` 3.

use ene_domain::id::{BlobId, CompanionId, MessageId, WorkSessionId};
use ene_domain::safety::{
    Answerer, ApprovalAnswer, FrozenCall, InteractionChoice, Stimulus, StimulusPatch,
    ToolApprovalContext,
};
use ene_domain::types::{LocalizedText, SpeakerKind, ToolDef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The input of an `on_stimulus` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OnStimulusInput {
    pub stimulus: Stimulus,
}

/// What an `on_stimulus` hook may answer. `Mutate` may only mask or annotate
/// the payload: the kind, source and urgency of a stimulus cannot be forged
/// or raised ([`StimulusPatch`] has no field for them).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnStimulusOutput {
    Continue,
    Mutate { patch: StimulusPatch },
    Drop,
}

/// The input of a `before_turn` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BeforeTurnInput {
    pub companion_id: CompanionId,
    /// Whether the prompt is built for a work session rather than the head.
    pub is_work_session: bool,
    #[serde(default)]
    pub work_session_id: Option<WorkSessionId>,
    #[serde(default)]
    pub user_text: Option<String>,
    #[serde(default)]
    pub recent_summary: Option<String>,
    /// What woke the companion, when it was not the person: a schedule, an
    /// observation, a work run. Recall reads it; it is never the person's words.
    #[serde(default)]
    pub stimulus_text: Option<String>,
    /// The workspace paths and node ids this work session acts on, so a
    /// contribution can be about what the session is working with.
    #[serde(default)]
    pub context_scopes: Vec<String>,
}

/// The only two slots a `before_turn` hook may write into. Contributions are
/// joined deterministically by plugin id so the prompt prefix cache holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PromptContribution {
    /// Static head, cached across sessions (after `Profile`).
    #[serde(default)]
    pub static_prefix: Option<String>,
    /// Per-turn tail, never saved to the conversation log.
    #[serde(default)]
    pub dynamic_tail: Option<String>,
}

/// The input of a `before_tool` hook: the frozen call plus the read-only
/// approval context of the work session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BeforeToolInput {
    pub call: FrozenCall,
    pub context: ToolApprovalContext,
}

/// What a `before_tool` hook may answer. The kernel takes the strictest verdict
/// of the whole chain (`Allow` < `Ask` < `Deny`), so one `Deny` is final.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BeforeToolVerdict {
    Allow,
    Ask(AskRequest),
    Deny { reason: String },
}

/// One confirmation a `before_tool` hook asks for. The kernel builds the card,
/// saves it and resumes the call; the hook only says what to ask and of whom.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AskRequest {
    pub reason: LocalizedText,
    pub answerer: Answerer,
    /// The wider scopes this hook offers to allow at once, usually empty.
    #[serde(default)]
    pub choices: Vec<InteractionChoice>,
}

/// How a tool call ended. `Denied` and `Cancelled` mean it never ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Succeeded,
    Failed,
    Denied,
    Cancelled,
}

/// The input of an `after_tool` hook (notification only, no output).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AfterToolInput {
    pub call: FrozenCall,
    pub outcome: ToolOutcome,
    pub duration_ms: u64,
    #[serde(default)]
    pub summary: Option<String>,
    /// The definition of the tool that ran, as the head was shown it; `None`
    /// when the caller does not know it.
    #[serde(default)]
    pub tool: Option<ToolDef>,
    /// Who answered the confirmation this call waited on, when it waited on
    /// one, so a hook can save the permission the person gave.
    #[serde(default)]
    pub answer: Option<ApprovalAnswer>,
}

/// One message of the raw log fragment an `on_compact` hook receives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OnCompactInput {
    pub companion_id: CompanionId,
    pub start_message_id: MessageId,
    pub end_message_id: MessageId,
    pub messages: Vec<CompactMessage>,
}

/// How much history an erase removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EraseScope {
    /// A history erase: only conversation-derived data goes.
    Conversation,
    /// A plugin data reset (`DELETE /v1/plugins/{id}/data`): everything goes.
    All,
}

/// The input of an `on_history_erased` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OnHistoryErasedInput {
    pub scope: EraseScope,
    /// Set when only one companion's data was reset.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
}

/// The input of an `on_companion_deleted` hook.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OnCompanionDeletedInput {
    pub companion_id: CompanionId,
}

/// The result of one tool run, returned to the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCallOutput {
    pub text: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub blob_ids: Vec<BlobId>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::id::WorkRunId;
    use ene_domain::safety::{CallScope, CallTarget};
    use serde_json::json;

    fn frozen_call() -> FrozenCall {
        FrozenCall::new(
            CallTarget::Core,
            "workspace.write".to_owned(),
            json!({"path": "a.txt"}),
            CallScope::WorkRun {
                session_id: WorkSessionId::new_uuid(),
                run_id: WorkRunId::new_uuid(),
            },
        )
    }

    fn ask_request() -> AskRequest {
        AskRequest {
            reason: LocalizedText::Plain("Send?".to_owned()),
            answerer: Answerer::User,
            choices: Vec::new(),
        }
    }

    #[test]
    fn on_stimulus_output_variants_are_snake_case() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::to_value(OnStimulusOutput::Continue)?,
            json!("continue")
        );
        assert_eq!(serde_json::to_value(OnStimulusOutput::Drop)?, json!("drop"));
        let mutate = OnStimulusOutput::Mutate {
            patch: StimulusPatch {
                text: Some("masked".to_owned()),
                ..StimulusPatch::default()
            },
        };
        let value = serde_json::to_value(&mutate)?;
        assert_eq!(value["mutate"]["patch"]["text"], json!("masked"));
        let decoded: OnStimulusOutput = serde_json::from_value(value)?;
        assert_eq!(decoded, mutate);
        Ok(())
    }

    #[test]
    fn before_tool_verdicts_roundtrip() -> anyhow::Result<()> {
        let deny = BeforeToolVerdict::Deny {
            reason: "external send".to_owned(),
        };
        let value = serde_json::to_value(&deny)?;
        assert_eq!(value["deny"]["reason"], json!("external send"));
        assert_eq!(serde_json::from_value::<BeforeToolVerdict>(value)?, deny);

        let ask = BeforeToolVerdict::Ask(ask_request());
        let value = serde_json::to_value(&ask)?;
        assert_eq!(value["ask"]["answerer"], json!("user"));
        assert_eq!(serde_json::from_value::<BeforeToolVerdict>(value)?, ask);
        assert_eq!(
            serde_json::to_value(BeforeToolVerdict::Allow)?,
            json!("allow")
        );
        Ok(())
    }

    #[test]
    fn after_tool_says_whether_the_call_ran() -> anyhow::Result<()> {
        let input = AfterToolInput {
            call: frozen_call(),
            outcome: ToolOutcome::Denied,
            duration_ms: 3,
            summary: None,
            tool: None,
            answer: None,
        };
        let value = serde_json::to_value(&input)?;
        assert_eq!(value["outcome"], json!("denied"));
        assert_eq!(serde_json::from_value::<AfterToolInput>(value)?, input);
        Ok(())
    }

    #[test]
    fn compact_and_erase_inputs_roundtrip() -> anyhow::Result<()> {
        let compact = OnCompactInput {
            companion_id: CompanionId::from("ene"),
            start_message_id: MessageId::new_uuid(),
            end_message_id: MessageId::new_uuid(),
            messages: vec![CompactMessage {
                id: MessageId::new_uuid(),
                speaker_kind: SpeakerKind::User,
                speaker_name: "user".to_owned(),
                text: "hi".to_owned(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
            }],
        };
        let value = serde_json::to_value(&compact)?;
        assert_eq!(value["messages"][0]["text"], json!("hi"));
        assert_eq!(serde_json::from_value::<OnCompactInput>(value)?, compact);

        let erased = OnHistoryErasedInput {
            scope: EraseScope::All,
            companion_id: None,
        };
        let value = serde_json::to_value(&erased)?;
        assert_eq!(value["scope"], json!("all"));
        assert_eq!(
            serde_json::from_value::<OnHistoryErasedInput>(value)?,
            erased
        );
        Ok(())
    }

    #[test]
    fn tool_call_output_defaults() -> anyhow::Result<()> {
        let output: ToolCallOutput = serde_json::from_value(json!({"text": "ok"}))?;
        assert!(!output.is_error);
        assert_eq!(output.blob_ids, Vec::new());
        assert_eq!(
            serde_json::to_value(ToolCallOutput {
                text: "bad".to_owned(),
                is_error: true,
                blob_ids: vec![BlobId::new_uuid()],
            })?["is_error"],
            json!(true)
        );
        Ok(())
    }

    #[test]
    fn before_turn_input_and_contribution_roundtrip() -> anyhow::Result<()> {
        let input = BeforeTurnInput {
            companion_id: CompanionId::from("ene"),
            is_work_session: false,
            work_session_id: None,
            user_text: Some("hello".to_owned()),
            recent_summary: None,
            stimulus_text: None,
            context_scopes: Vec::new(),
        };
        let value = serde_json::to_value(&input)?;
        assert_eq!(value["is_work_session"], json!(false));
        assert_eq!(serde_json::from_value::<BeforeTurnInput>(value)?, input);

        // A turn a stimulus woke says what woke it, and what the session acts
        // on, without either being the person's words.
        let woken = BeforeTurnInput {
            companion_id: CompanionId::from("ene"),
            is_work_session: true,
            work_session_id: Some(WorkSessionId::new_uuid()),
            user_text: None,
            recent_summary: None,
            stimulus_text: Some("予定の時間です".to_owned()),
            context_scopes: vec!["/v/dev/ene-v2".to_owned(), "node_home".to_owned()],
        };
        let value = serde_json::to_value(&woken)?;
        assert_eq!(value["stimulus_text"], json!("予定の時間です"));
        assert_eq!(value["context_scopes"][1], json!("node_home"));
        assert_eq!(serde_json::from_value::<BeforeTurnInput>(value)?, woken);

        let contribution = PromptContribution {
            static_prefix: Some("prefix".to_owned()),
            dynamic_tail: None,
        };
        let value = serde_json::to_value(&contribution)?;
        assert_eq!(value["static_prefix"], json!("prefix"));
        assert_eq!(
            serde_json::from_value::<PromptContribution>(value)?,
            contribution
        );
        Ok(())
    }
}
