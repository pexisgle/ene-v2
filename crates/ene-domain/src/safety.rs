//! The data behind the safety invariants: the unified `Stimulus` and what a
//! hook may change about it, the `FrozenCall` a tool pipeline fixes before its
//! hooks start, and the `InteractionRequest` a confirmation asks with.

use crate::{
    id::{BlobId, ClientId, CompanionId, PluginId, TurnId, WatchId, WorkRunId, WorkSessionId},
    types::{LocalizedText, Risk, SpeakerKind, ToolDef, Urgency, WorkOrigin},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// A UTF-8 text attachment that came with a stimulus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Attachment {
    pub name: String,
    pub content: String,
}

/// Where a stimulus came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
    #[serde(rename = "work.finished")]
    WorkFinished,
    #[serde(rename = "work.progress")]
    WorkProgress,
    #[serde(rename = "work.asked")]
    WorkAsked,
    #[serde(rename = "interaction.opened")]
    InteractionOpened,
    #[serde(rename = "companion.relay")]
    CompanionRelay,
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
            Self::PresenceTouch | Self::TimeIdle | Self::CompanionRelay => Urgency::DropIfBusy,
            _ => Urgency::Queue,
        }
    }

    /// Whether a host plugin may emit this kind of stimulus.
    pub fn plugin_emittable(self) -> bool {
        matches!(self, Self::ScheduleDue | Self::PluginEvent)
    }
}

/// One event from the world or the host, delivered to the attention layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    pub watch_ids: Vec<WatchId>,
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
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CallTarget {
    Plugin { plugin_id: PluginId },
    Node { client_id: ClientId },
    Core,
}

/// The run or turn a tool call belongs to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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

    /// The canonical SHA-256 of the arguments, hex encoded: equal arguments
    /// digest equal however their keys were ordered.
    pub fn arguments_digest(&self) -> String {
        let mut canonical = self.arguments.clone();
        canonical.sort_all_objects();
        hex::encode(Sha256::digest(canonical.to_string().as_bytes()))
    }
}

/// One turn of the recent conversation, given to the hooks so the Auto
/// screening can judge the call against what was just said.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolApprovalContext {
    pub work_session_id: WorkSessionId,
    pub goal: String,
    pub origin: WorkOrigin,
    #[serde(default)]
    pub recent_observation_text: Option<String>,
    #[serde(default)]
    pub recent_blob_ids: Vec<BlobId>,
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalAnswer {
    pub answerer: Answerer,
    #[serde(default)]
    pub choice_id: Option<String>,
}

/// Who may answer a confirmation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Answerer {
    /// The head may absorb it when the conversation already authorizes it.
    Companion,
    /// Only the person's own answer passes.
    User,
}

/// How a choice button is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InteractionChoiceStyle {
    Primary,
    Secondary,
    Danger,
    LastingWarning,
}

/// One way to answer an interaction request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InteractionChoice {
    pub id: String,
    pub label: LocalizedText,
    pub style: InteractionChoiceStyle,
    #[serde(default)]
    pub detail: Option<LocalizedText>,
}

/// A confirmation request, saved with its `FrozenCall` until it is answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InteractionRequest {
    pub answerer: Answerer,
    pub title: LocalizedText,
    pub source_label: String,
    pub operation: String,
    #[serde(default)]
    pub subjects: Vec<String>,
    pub arguments_json: String,
    pub risk: Risk,
    #[serde(default)]
    pub command: bool,
    #[serde(default)]
    pub choices: Vec<InteractionChoice>,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

impl InteractionRequest {
    /// Moves the confirmation from the companion to the person, the
    /// `companion -> user` escalation. Returns `true` when it escalated,
    /// `false` when the person's answer was already required.
    pub fn escalate_to_user(&mut self) -> bool {
        if self.answerer == Answerer::User {
            return false;
        }
        self.answerer = Answerer::User;
        true
    }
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
            watch_ids: Vec::new(),
            blob_ids: vec![BlobId::new_uuid()],
            local_only: false,
            expires_at: None,
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn a_patch_never_raises_urgency() {
        let mut s = stimulus(Urgency::Queue);
        s.apply_patch(StimulusPatch {
            urgency_downgrade: Some(Urgency::Interrupt),
            ..StimulusPatch::default()
        });
        assert_eq!(s.urgency, Urgency::Queue, "an upgrade is refused");

        s.apply_patch(StimulusPatch {
            urgency_downgrade: Some(Urgency::Background),
            ..StimulusPatch::default()
        });
        assert_eq!(s.urgency, Urgency::Background);

        s.apply_patch(StimulusPatch {
            urgency_downgrade: Some(Urgency::DropIfBusy),
            ..StimulusPatch::default()
        });
        assert_eq!(s.urgency, Urgency::Background, "no raise after a downgrade");
    }

    #[test]
    fn a_patch_changes_only_what_it_may() {
        let mut s = stimulus(Urgency::Interrupt);
        let blobs = s.blob_ids.clone();
        s.apply_patch(StimulusPatch {
            text: Some("masked".to_owned()),
            drop_blobs: true,
            urgency_downgrade: None,
            metadata: BTreeMap::from([("k".to_owned(), json!(1))]),
        });
        assert_eq!(s.text.as_deref(), Some("masked"));
        assert_eq!(s.blob_ids, Vec::<BlobId>::new());
        assert_eq!(s.kind, StimulusKind::UserText);
        assert_eq!(s.source_client_id, Some(ClientId::from("desk-01")));
        assert!(!s.local_only);
        assert_eq!(s.metadata.get("k"), Some(&json!(1)));
        assert_eq!(blobs.len(), 1);
    }

    #[test]
    fn a_stimulus_keeps_its_expiry_across_a_patch_and_old_rows() -> anyhow::Result<()> {
        let mut s = stimulus(Urgency::Queue);
        assert_eq!(s.expires_at, None, "a stimulus without a deadline has none");
        s.expires_at = Some("2026-01-01T00:10:00Z".to_owned());
        s.apply_patch(StimulusPatch {
            text: Some("masked".to_owned()),
            ..StimulusPatch::default()
        });
        assert_eq!(
            s.expires_at.as_deref(),
            Some("2026-01-01T00:10:00Z"),
            "a patch cannot move the deadline"
        );

        // A row serialized before the field existed still deserializes.
        let old = json!({
            "id": "s1",
            "kind": "user.text",
            "urgency": "queue",
            "text": "hello",
        });
        let decoded: Stimulus = serde_json::from_value(old)?;
        assert_eq!(decoded.expires_at, None);
        Ok(())
    }

    #[test]
    fn the_arguments_digest_is_canonical() {
        let scope = CallScope::DialogueTurn {
            turn_id: TurnId::new_uuid(),
        };
        let a = FrozenCall::new(
            CallTarget::Core,
            "memory".to_owned(),
            json!({"b": 2, "a": {"y": 1, "x": 0}}),
            scope.clone(),
        );
        let b = FrozenCall::new(
            CallTarget::Core,
            "memory".to_owned(),
            json!({"a": {"x": 0, "y": 1}, "b": 2}),
            scope,
        );
        assert_eq!(a.arguments_digest(), b.arguments_digest());
        assert_eq!(a.arguments_digest().len(), 64);

        let c = FrozenCall::new(
            CallTarget::Core,
            "memory".to_owned(),
            json!({"a": 1}),
            CallScope::DialogueTurn {
                turn_id: TurnId::new_uuid(),
            },
        );
        assert_ne!(a.arguments_digest(), c.arguments_digest());
    }

    #[test]
    fn stimulus_kinds_have_stable_serde_names() -> anyhow::Result<()> {
        let cases = [
            (StimulusKind::UserText, "user.text"),
            (StimulusKind::PresenceTouch, "presence.touch"),
            (StimulusKind::PresenceObservation, "presence.observation"),
            (StimulusKind::PresenceReturned, "presence.returned"),
            (StimulusKind::NodeEvent, "node.event"),
            (StimulusKind::TimeIdle, "time.idle"),
            (StimulusKind::ScheduleDue, "schedule.due"),
            (StimulusKind::WorkFinished, "work.finished"),
            (StimulusKind::WorkProgress, "work.progress"),
            (StimulusKind::WorkAsked, "work.asked"),
            (StimulusKind::InteractionOpened, "interaction.opened"),
            (StimulusKind::CompanionRelay, "companion.relay"),
            (StimulusKind::PluginEvent, "plugin.event"),
        ];
        assert_eq!(cases.len(), 13);
        for (kind, name) in cases {
            assert_eq!(serde_json::to_value(kind)?, json!(name));
            assert_eq!(serde_json::from_value::<StimulusKind>(json!(name))?, kind);
        }
        Ok(())
    }

    #[test]
    fn stimulus_kind_drop_rules() {
        let droppable = [
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
            StimulusKind::PluginEvent,
        ];
        let all = [
            StimulusKind::UserText,
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::PresenceReturned,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
            StimulusKind::ScheduleDue,
            StimulusKind::WorkFinished,
            StimulusKind::WorkProgress,
            StimulusKind::WorkAsked,
            StimulusKind::InteractionOpened,
            StimulusKind::CompanionRelay,
            StimulusKind::PluginEvent,
        ];
        for kind in all {
            assert_eq!(kind.can_drop(), droppable.contains(&kind), "{kind:?}");
        }
    }

    #[test]
    fn stimulus_kind_max_urgency() {
        assert_eq!(StimulusKind::UserText.max_urgency(), Urgency::Interrupt);
        for kind in [
            StimulusKind::PresenceObservation,
            StimulusKind::PresenceReturned,
            StimulusKind::NodeEvent,
            StimulusKind::ScheduleDue,
            StimulusKind::WorkFinished,
            StimulusKind::WorkProgress,
            StimulusKind::WorkAsked,
            StimulusKind::InteractionOpened,
            StimulusKind::PluginEvent,
        ] {
            assert_eq!(kind.max_urgency(), Urgency::Queue, "{kind:?}");
        }
        for kind in [
            StimulusKind::PresenceTouch,
            StimulusKind::TimeIdle,
            StimulusKind::CompanionRelay,
        ] {
            assert_eq!(kind.max_urgency(), Urgency::DropIfBusy, "{kind:?}");
        }
    }

    #[test]
    fn stimulus_kind_emittable_by_plugins() {
        let plugin_kinds = [StimulusKind::ScheduleDue, StimulusKind::PluginEvent];
        let all = [
            StimulusKind::UserText,
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::PresenceReturned,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
            StimulusKind::ScheduleDue,
            StimulusKind::WorkFinished,
            StimulusKind::WorkProgress,
            StimulusKind::WorkAsked,
            StimulusKind::InteractionOpened,
            StimulusKind::CompanionRelay,
            StimulusKind::PluginEvent,
        ];
        for kind in all {
            assert_eq!(
                kind.plugin_emittable(),
                plugin_kinds.contains(&kind),
                "{kind:?}"
            );
        }
    }

    fn request(answerer: Answerer) -> InteractionRequest {
        InteractionRequest {
            answerer,
            title: LocalizedText::Plain("Confirm".to_owned()),
            source_label: "ene.approval".to_owned(),
            operation: "send".to_owned(),
            subjects: Vec::new(),
            arguments_json: "{}".to_owned(),
            risk: Risk::External,
            command: false,
            choices: Vec::new(),
            ttl_seconds: None,
        }
    }

    #[test]
    fn a_companion_confirmation_escalates_to_the_user() {
        let mut req = request(Answerer::Companion);
        assert!(req.escalate_to_user(), "companion escalates");
        assert_eq!(req.answerer, Answerer::User);
        assert!(!req.escalate_to_user(), "escalating again changes nothing");
        assert_eq!(req.answerer, Answerer::User);

        let mut req = request(Answerer::User);
        assert!(!req.escalate_to_user(), "already the user's answer");
        assert_eq!(req.answerer, Answerer::User);
    }

    #[test]
    fn approval_context_carries_recent_turns() -> anyhow::Result<()> {
        let context: ToolApprovalContext = serde_json::from_value(json!({
            "work_session_id": "s",
            "goal": "g",
            "origin": "user",
        }))?;
        assert_eq!(context.recent_turns, Vec::new());

        let context: ToolApprovalContext = serde_json::from_value(json!({
            "work_session_id": "s",
            "goal": "g",
            "origin": "user",
            "recent_turns": [
                { "speaker_kind": "user", "speaker_name": "me", "text": "send it" },
                { "speaker_kind": "companion", "speaker_name": "ene", "text": "ok" },
            ],
        }))?;
        assert_eq!(context.recent_turns.len(), 2);
        assert_eq!(context.recent_turns[0].speaker_kind, SpeakerKind::User);
        assert_eq!(context.recent_turns[1].speaker_kind, SpeakerKind::Companion);
        assert_eq!(context.recent_turns[1].text, "ok");
        Ok(())
    }

    #[test]
    fn call_types_are_tagged() -> anyhow::Result<()> {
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
}
