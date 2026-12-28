//! The input and output types of every standard hook, plus the tagged
//! [`HookInput`] / [`HookOutput`] envelopes the kernel and the RPC adapter
//! pass around. The safety invariants (veto, fail-closed, frozen calls) are
//! enforced by the kernel over these types; see `docs/design/plugins.md` 3.

use ene_domain::id::{BlobId, CompanionId, InteractionId, MessageId, WorkSessionId};
use ene_domain::safety::{
    FrozenCall, InteractionRequest, Stimulus, StimulusPatch, ToolApprovalContext,
};
use ene_domain::types::SpeakerKind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

/// What a `before_tool` hook may answer. One `Deny` is final (veto).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BeforeToolOutput {
    Continue,
    Deny {
        reason: String,
    },
    /// Park the call and wait for an answer to this request.
    Suspend {
        request: InteractionRequest,
    },
}

/// The input of `resume_interaction`, called once an `InteractionRequest`
/// has been answered. Carries the frozen call and the original request so
/// the hook can restore its decision after a restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResumeInteractionInput {
    pub interaction_id: InteractionId,
    pub call: FrozenCall,
    pub request: InteractionRequest,
    /// The id of the chosen [`ene_domain::safety::InteractionChoice`].
    pub choice_id: String,
}

/// What `resume_interaction` may answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeInteractionOutput {
    Continue,
    Deny { reason: String },
}

/// The input of an `after_tool` hook (notification only, no output).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AfterToolInput {
    pub call: FrozenCall,
    pub succeeded: bool,
    pub duration_ms: u64,
    #[serde(default)]
    pub summary: Option<String>,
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
    /// Set when another companion already forgot this message; no new shared
    /// memory may be built from it.
    #[serde(default)]
    pub forgotten_by_other: bool,
}

/// The input of an `on_compact` hook, fired in parallel with the core
/// summary over the same message range and timeline generation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OnCompactInput {
    pub companion_id: CompanionId,
    /// The `timeline_epoch` when the range was fixed. If it has advanced by
    /// commit time, the extraction must be discarded and retried.
    pub timeline_epoch: u64,
    pub start_message_id: MessageId,
    pub end_message_id: MessageId,
    pub messages: Vec<CompactMessage>,
}

/// The input of an `on_action` hook: one `POST /v1/plugins/{id}/action`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OnActionInput {
    /// The action name, e.g. `memory.list`.
    pub action: String,
    #[serde(default)]
    pub params: Value,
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

/// Every hook input, tagged by the event that carries it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", content = "input", rename_all = "snake_case")]
pub enum HookInput {
    OnStimulus(OnStimulusInput),
    BeforeTurn(BeforeTurnInput),
    BeforeTool(BeforeToolInput),
    AfterTool(AfterToolInput),
    OnCompact(OnCompactInput),
    OnAction(OnActionInput),
    OnHistoryErased(OnHistoryErasedInput),
    OnCompanionDeleted(OnCompanionDeletedInput),
}

/// Every hook output, tagged by the event that carries it. The notification
/// hooks (`after_tool`, `on_compact`, `on_history_erased`,
/// `on_companion_deleted`) answer with their tag alone: only `Ok` / `Err`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", content = "output", rename_all = "snake_case")]
pub enum HookOutput {
    OnStimulus(OnStimulusOutput),
    BeforeTurn(PromptContribution),
    BeforeTool(BeforeToolOutput),
    AfterTool,
    OnCompact,
    /// `on_action` answers with any JSON.
    OnAction(Value),
    OnHistoryErased,
    OnCompanionDeleted,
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
    use ene_domain::safety::{Answerer, CallScope, CallTarget};
    use ene_domain::types::{Risk, WorkOrigin};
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

    fn approval_context() -> ToolApprovalContext {
        ToolApprovalContext {
            work_session_id: WorkSessionId::new_uuid(),
            goal: "fix the test".to_owned(),
            origin: WorkOrigin::User,
            recent_observation_text: None,
            recent_blob_ids: Vec::new(),
        }
    }

    fn interaction_request() -> InteractionRequest {
        InteractionRequest {
            answerer: Answerer::User,
            title: ene_domain::types::LocalizedText::Plain("Send?".to_owned()),
            source_label: "ene.approval".to_owned(),
            operation: "mail.send".to_owned(),
            subjects: Vec::new(),
            arguments_json: "{}".to_owned(),
            risk: Risk::External,
            command: false,
            choices: Vec::new(),
            ttl_seconds: None,
        }
    }

    #[test]
    fn hook_input_is_tagged_by_event() -> anyhow::Result<()> {
        let input = HookInput::BeforeTool(BeforeToolInput {
            call: frozen_call(),
            context: approval_context(),
        });
        let value = serde_json::to_value(&input)?;
        assert_eq!(value["event"], json!("before_tool"));
        assert!(value["input"]["call"].is_object());
        assert!(value["input"]["context"].is_object());
        let decoded: HookInput = serde_json::from_value(value)?;
        assert_eq!(decoded, input);
        Ok(())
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
    fn before_tool_output_deny_and_suspend_roundtrip() -> anyhow::Result<()> {
        let deny = BeforeToolOutput::Deny {
            reason: "external send".to_owned(),
        };
        let value = serde_json::to_value(&deny)?;
        assert_eq!(value["deny"]["reason"], json!("external send"));
        assert_eq!(serde_json::from_value::<BeforeToolOutput>(value)?, deny);

        let suspend = BeforeToolOutput::Suspend {
            request: interaction_request(),
        };
        let value = serde_json::to_value(&suspend)?;
        assert_eq!(value["suspend"]["request"]["answerer"], json!("user"));
        assert_eq!(serde_json::from_value::<BeforeToolOutput>(value)?, suspend);
        assert_eq!(
            serde_json::to_value(BeforeToolOutput::Continue)?,
            json!("continue")
        );
        Ok(())
    }

    #[test]
    fn hook_output_covers_every_event() -> anyhow::Result<()> {
        let cases: Vec<(HookOutput, &str)> = vec![
            (
                HookOutput::OnStimulus(OnStimulusOutput::Continue),
                "on_stimulus",
            ),
            (
                HookOutput::BeforeTurn(PromptContribution::default()),
                "before_turn",
            ),
            (
                HookOutput::BeforeTool(BeforeToolOutput::Continue),
                "before_tool",
            ),
            (HookOutput::AfterTool, "after_tool"),
            (HookOutput::OnCompact, "on_compact"),
            (HookOutput::OnAction(json!({"ok": true})), "on_action"),
            (HookOutput::OnHistoryErased, "on_history_erased"),
            (HookOutput::OnCompanionDeleted, "on_companion_deleted"),
        ];
        for (output, event) in cases {
            let value = serde_json::to_value(&output)?;
            assert_eq!(value["event"], json!(event), "{event}");
            let decoded: HookOutput = serde_json::from_value(value)?;
            assert_eq!(decoded, output, "{event}");
        }
        Ok(())
    }

    #[test]
    fn resume_interaction_roundtrips() -> anyhow::Result<()> {
        let input = ResumeInteractionInput {
            interaction_id: InteractionId::new_uuid(),
            call: frozen_call(),
            request: interaction_request(),
            choice_id: "allow".to_owned(),
        };
        let value = serde_json::to_value(&input)?;
        let decoded: ResumeInteractionInput = serde_json::from_value(value)?;
        assert_eq!(decoded, input);

        let deny = ResumeInteractionOutput::Deny {
            reason: "no".to_owned(),
        };
        assert_eq!(
            serde_json::from_value::<ResumeInteractionOutput>(serde_json::to_value(&deny)?)?,
            deny
        );
        Ok(())
    }

    #[test]
    fn compact_and_erase_inputs_roundtrip() -> anyhow::Result<()> {
        let compact = HookInput::OnCompact(OnCompactInput {
            companion_id: CompanionId::from("ene"),
            timeline_epoch: 3,
            start_message_id: MessageId::new_uuid(),
            end_message_id: MessageId::new_uuid(),
            messages: vec![CompactMessage {
                id: MessageId::new_uuid(),
                speaker_kind: SpeakerKind::User,
                speaker_name: "user".to_owned(),
                text: "hi".to_owned(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
                forgotten_by_other: false,
            }],
        });
        let value = serde_json::to_value(&compact)?;
        assert_eq!(value["event"], json!("on_compact"));
        assert_eq!(
            value["input"]["messages"][0]["forgotten_by_other"],
            json!(false)
        );
        assert_eq!(serde_json::from_value::<HookInput>(value)?, compact);

        let erased = HookInput::OnHistoryErased(OnHistoryErasedInput {
            scope: EraseScope::All,
            companion_id: None,
        });
        let value = serde_json::to_value(&erased)?;
        assert_eq!(value["input"]["scope"], json!("all"));
        assert_eq!(serde_json::from_value::<HookInput>(value)?, erased);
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
        let input = HookInput::BeforeTurn(BeforeTurnInput {
            companion_id: CompanionId::from("ene"),
            is_work_session: false,
            work_session_id: None,
            user_text: Some("hello".to_owned()),
            recent_summary: None,
        });
        let value = serde_json::to_value(&input)?;
        assert_eq!(value["event"], json!("before_turn"));
        assert_eq!(serde_json::from_value::<HookInput>(value)?, input);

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
