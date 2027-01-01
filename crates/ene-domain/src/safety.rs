//! The data behind the safety invariants: the unified `Stimulus` and what a
//! hook may change about it, and the `FrozenCall` a tool pipeline fixes before its
//! hooks start.

use crate::{
    id::{BlobId, ClientId, CompanionId, PluginId, TurnId, WorkRunId, WorkSessionId},
    types::{LocalizedText, SpeakerKind, ToolDef, Urgency, WorkOrigin},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

/// A UTF-8 text attachment that came with a stimulus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Attachment {
    pub name: String,
    pub content: String,
}

/// Where a stimulus came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum StimulusKind {
    #[serde(rename = "user.text")]
    UserText,
    #[serde(rename = "presence.touch")]
    PresenceTouch,
    #[serde(rename = "presence.observation")]
    PresenceObservation,
    #[serde(rename = "presence.returned")]
    PresenceReturned,
    #[serde(rename = "node.event")]
    NodeEvent,
    #[serde(rename = "time.idle")]
    TimeIdle,
    #[serde(rename = "schedule.due")]
    ScheduleDue,
    #[serde(rename = "plugin.event")]
    PluginEvent,
}

impl StimulusKind {
    /// Whether the attention layer may drop this stimulus when it is busy.
    pub fn can_drop(self) -> bool {
        matches!(
            self,
            Self::PresenceTouch
                | Self::PresenceObservation
                | Self::NodeEvent
                | Self::TimeIdle
                | Self::PluginEvent
        )
    }

    /// The highest urgency this kind of stimulus may ask for.
    pub fn max_urgency(self) -> Urgency {
        match self {
            Self::UserText => Urgency::Interrupt,
            Self::PresenceTouch | Self::TimeIdle => Urgency::DropIfBusy,
            _ => Urgency::Queue,
        }
    }

    /// Whether a host plugin may emit this kind of stimulus.
    pub fn plugin_emittable(self) -> bool {
        matches!(self, Self::ScheduleDue | Self::PluginEvent)
    }
}

/// One event from the world or the host, delivered to the attention layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Stimulus {
    pub id: String,
    pub kind: StimulusKind,
    pub urgency: Urgency,
    #[serde(default)]
    pub source_client_id: Option<ClientId>,
    #[serde(default)]
    pub target_companion_id: Option<CompanionId>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub blob_ids: Vec<BlobId>,
    #[serde(default)]
    pub local_only: bool,
    /// The ISO 8601 instant after which this stimulus is not worth delivering
    /// any more, so a queued one that waited too long is dropped instead of
    /// answered late. Deliberately absent from [`StimulusPatch`]: a hook may
    /// neither shorten nor extend it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// What an `on_stimulus` hook may change about a stimulus. The kind, the
/// source, the target, `local_only` and `expires_at` are deliberately absent: a
/// hook cannot forge the person's words or raise urgency.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StimulusPatch {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub drop_blobs: bool,
    #[serde(default)]
    pub urgency_downgrade: Option<Urgency>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

impl Stimulus {
    /// Applies a hook's patch. The urgency only ever moves down: a downgrade
    /// is applied when its rank is at most the current one.
    pub fn apply_patch(&mut self, patch: StimulusPatch) {
        if let Some(text) = patch.text {
            self.text = Some(text);
        }
        if patch.drop_blobs {
            self.blob_ids.clear();
        }
        if let Some(downgrade) = patch.urgency_downgrade
            && downgrade.rank() <= self.urgency.rank()
        {
            self.urgency = downgrade;
        }
        self.metadata.extend(patch.metadata);
    }
}

/// Who or what a tool call targets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CallTarget {
    Plugin { plugin_id: PluginId },
    Node { client_id: ClientId },
    Core,
}

/// The run or turn a tool call belongs to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CallScope {
    WorkRun {
        session_id: WorkSessionId,
        run_id: WorkRunId,
    },
    DialogueTurn {
        turn_id: TurnId,
    },
}

/// A tool call fixed before the hook chain starts. The target, tool, arguments
/// and scope cannot change afterwards, so what the hooks approved is what runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct FrozenCall {
    target: CallTarget,
    tool_name: String,
    arguments: serde_json::Value,
    scope: CallScope,
}

impl FrozenCall {
    /// Fixes one call. Normalize the arguments before freezing them.
    pub fn new(
        target: CallTarget,
        tool_name: String,
        arguments: serde_json::Value,
        scope: CallScope,
    ) -> Self {
        Self {
            target,
            tool_name,
            arguments,
            scope,
        }
    }

    pub fn target(&self) -> &CallTarget {
        &self.target
    }

    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }

    pub fn arguments(&self) -> &serde_json::Value {
        &self.arguments
    }

    pub fn scope(&self) -> &CallScope {
        &self.scope
    }
}

/// One turn of the recent conversation, given to the hooks so the Auto
/// screening can judge the call against what was just said.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ConversationTurn {
    pub speaker_kind: SpeakerKind,
    pub speaker_name: String,
    pub text: String,
}

/// What a `before_tool` hook may read about the call's context: the work
/// session's goal and origin, and the previous step's observation.
///
/// Everything here is a read-only fact the kernel fixed before the hooks ran,
/// so a hook can judge the call but never steer it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ToolApprovalContext {
    pub work_session_id: WorkSessionId,
    pub goal: String,
    pub origin: WorkOrigin,
    #[serde(default)]
    pub recent_observation_text: Option<String>,
    /// The recent conversation turns, for one-roundtrip Auto screening.
    #[serde(default)]
    pub recent_turns: Vec<ConversationTurn>,
    /// Set only when the hooks run again right before a confirmed call runs.
    #[serde(default)]
    pub answer: Option<ApprovalAnswer>,
    /// The definition of the frozen tool, as its source declared it; `None`
    /// when the kernel does not know it.
    #[serde(default)]
    pub tool: Option<ToolDef>,
    /// The absolute paths of the folders the work session may use freely, so a
    /// hook need not ask about a write inside them. The first one is where a call
    /// runs when it names no working directory of its own.
    #[serde(default)]
    pub work_folders: Vec<String>,
}

/// Who answered a confirmation, and which offered choice they took. It lets a
/// hook save the permission the person gave before the call is let through.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ApprovalAnswer {
    pub answerer: Answerer,
    #[serde(default)]
    pub choice_id: Option<String>,
}

/// Who may answer a confirmation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Answerer {
    /// The head may absorb it when the conversation already authorizes it.
    Companion,
    /// Only the person's own answer passes.
    User,
}

/// How a choice button is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InteractionChoiceStyle {
    Primary,
    Secondary,
    Danger,
    LastingWarning,
}

/// One way to answer a confirmation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct InteractionChoice {
    pub id: String,
    pub label: LocalizedText,
    pub style: InteractionChoiceStyle,
    #[serde(default)]
    pub detail: Option<LocalizedText>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stimulus(urgency: Urgency) -> Stimulus {
        Stimulus {
            id: "s1".to_owned(),
            kind: StimulusKind::UserText,
            urgency,
            source_client_id: Some(ClientId::from("desk-01")),
            target_companion_id: None,
            text: Some("hello".to_owned()),
            attachments: Vec::new(),
            blob_ids: vec![BlobId::new_uuid()],
            local_only: false,
            expires_at: None,
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn a_patch_never_raises_urgency() {
        let mut s = stimulus(Urgency::Queue);
        for (asked, expected) in [
            (Urgency::Interrupt, Urgency::Queue),
            (Urgency::Background, Urgency::Background),
            (Urgency::DropIfBusy, Urgency::Background),
        ] {
            s.apply_patch(StimulusPatch {
                urgency_downgrade: Some(asked),
                ..StimulusPatch::default()
            });
            assert_eq!(s.urgency, expected, "asked {asked:?}");
        }
    }

    #[test]
    fn a_patch_changes_only_what_it_may() {
        let mut s = stimulus(Urgency::Interrupt);
        s.apply_patch(StimulusPatch {
            text: Some("masked".to_owned()),
            drop_blobs: true,
            urgency_downgrade: None,
            metadata: BTreeMap::from([("k".to_owned(), json!(1))]),
        });
        assert_eq!(s.text.as_deref(), Some("masked"));
        assert_eq!(s.blob_ids, Vec::<BlobId>::new());
        assert_eq!(s.metadata.get("k"), Some(&json!(1)));
        // The parts a hook may not touch kept their values.
        assert_eq!(s.kind, StimulusKind::UserText);
        assert_eq!(s.source_client_id, Some(ClientId::from("desk-01")));
        assert!(!s.local_only);
    }

    #[test]
    fn a_patch_cannot_move_the_deadline_and_an_old_row_still_reads() -> anyhow::Result<()> {
        let mut s = stimulus(Urgency::Queue);
        s.expires_at = Some("2026-01-01T00:10:00Z".to_owned());
        s.apply_patch(StimulusPatch {
            text: Some("masked".to_owned()),
            ..StimulusPatch::default()
        });
        assert_eq!(s.expires_at.as_deref(), Some("2026-01-01T00:10:00Z"));

        let decoded: Stimulus = serde_json::from_value(json!({
            "id": "s1", "kind": "user.text", "urgency": "queue", "text": "hello"
        }))?;
        assert_eq!(decoded.expires_at, None);
        Ok(())
    }

    #[test]
    fn each_stimulus_kind_keeps_its_drop_urgency_and_emitter_rules() {
        let all = [
            StimulusKind::UserText,
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::PresenceReturned,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
            StimulusKind::ScheduleDue,
            StimulusKind::PluginEvent,
        ];
        let droppable = [
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
            StimulusKind::PluginEvent,
        ];
        let emittable = [StimulusKind::ScheduleDue, StimulusKind::PluginEvent];
        for kind in all {
            assert_eq!(kind.can_drop(), droppable.contains(&kind), "{kind:?} drop");
            assert_eq!(
                kind.plugin_emittable(),
                emittable.contains(&kind),
                "{kind:?} emitter"
            );
            let urgency = match kind {
                StimulusKind::UserText => Urgency::Interrupt,
                StimulusKind::PresenceTouch | StimulusKind::TimeIdle => Urgency::DropIfBusy,
                _ => Urgency::Queue,
            };
            assert_eq!(kind.max_urgency(), urgency, "{kind:?} urgency");
        }
    }

    #[test]
    fn call_types_carry_their_tag() -> anyhow::Result<()> {
        let target = CallTarget::Plugin {
            plugin_id: PluginId::from("ene.approval"),
        };
        assert_eq!(
            serde_json::to_value(&target)?,
            json!({"type": "plugin", "plugin_id": "ene.approval"})
        );
        assert_eq!(
            serde_json::to_value(CallTarget::Core)?,
            json!({"type": "core"})
        );
        let scope = CallScope::WorkRun {
            session_id: WorkSessionId::from("s"),
            run_id: WorkRunId::from("r"),
        };
        assert_eq!(
            serde_json::to_value(&scope)?,
            json!({"type": "work_run", "session_id": "s", "run_id": "r"})
        );
        Ok(())
    }

    #[test]
    fn internally_tagged_call_schemas_keep_their_discriminator() -> anyhow::Result<()> {
        use utoipa::PartialSchema;

        // `CallTarget` / `CallScope` are `#[serde(tag = "type")]`: each variant
        // is one branch of a `oneOf` carrying the `type` discriminator.
        let target = serde_json::to_value(CallTarget::schema())?.to_string();
        assert!(target.contains("oneOf"), "target schema: {target}");
        assert!(target.contains("plugin"), "target schema: {target}");
        assert!(target.contains("core"), "target schema: {target}");
        let scope = serde_json::to_value(CallScope::schema())?.to_string();
        assert!(scope.contains("oneOf"), "scope schema: {scope}");
        assert!(scope.contains("work_run"), "scope schema: {scope}");
        assert!(scope.contains("dialogue_turn"), "scope schema: {scope}");
        Ok(())
    }
}
