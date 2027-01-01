//! The Control WS (`/v1/ws/control`) frames: pure JSON text frames inside the
//! common [`RawEnvelope`](crate::envelope::RawEnvelope) wrapper, per
//! `docs/api.md` section 3.
//!
//! Client -> Host messages are [`ClientControlMessage`], Host -> Client
//! messages are [`ServerControlMessage`]. Both derive serde with
//! `#[serde(tag = "type", content = "payload")]`, so the serde renames are the
//! single definition of the dot-separated kind strings;
//! [`ClientControlMessage::to_envelope`] / [`ClientControlMessage::from_envelope`]
//! wrap and unwrap the full wire frame.
//!
//! The state and settings views ([`CompanionState`], [`ConnectionRecordView`],
//! ...) live here because the `state.*` frames are their primary consumer;
//! the HTTP DTOs in [`crate::http`] reuse them so both transports name one
//! type. Domain concepts (`ToolDef`, `StimulusKind`,
//! `Expression`, the id newtypes) come from `ene-domain` directly.

use crate::envelope::{RawEnvelope, envelope_of, message_from_envelope};
use ene_domain::expression::Expression;
use ene_domain::id::{
    BlobId, ClientId, CompanionId, ConnectionId, MessageId, PluginId, TurnId, UtteranceId,
};
use ene_domain::safety::{Attachment, StimulusKind};
use ene_domain::types::{BodyCatalog, ClientRole, ErrorReason, SpeakerKind, Urgency};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

/// The bearer token a `hello` carries when the HTTP upgrade did not
/// authenticate the connection already.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HelloAuth {
    pub token: String,
}

/// What a presence declares in `hello.presence`: the body expression catalog
/// it can play.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct PresenceCaps {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<BodyCatalog>,
}

/// What a node declares in `hello.node`. The role alone, until a node offers
/// tools.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct NodeCaps {}

/// The first frame a client sends on a Control WS connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HelloPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<HelloAuth>,
    pub client_id: ClientId,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceCaps>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeCaps>,
}

/// A re-declaration of what a connected client is, on the same connection.
/// `presence` and `node` are full replacements, not partial patches: the
/// client sends each whole value, not just the changed parts, and the host
/// replaces the stored declaration wholesale. An absent or `null` field
/// leaves the current declaration unchanged.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ClientUpdatePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceCaps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeCaps>,
}

/// What a touch, an observation or a node event carries. The host sets the
/// kind from the entrance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StimulusInput {
    pub urgency: Urgency,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_companion_id: Option<CompanionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub blob_ids: Vec<BlobId>,
    #[serde(default)]
    pub local_only: bool,
    /// The application this observation is about, when the device names one:
    /// the host keeps it as the stimulus' `app` metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

/// Every frame a client can send on the Control WS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", content = "payload")]
pub enum ClientControlMessage {
    #[serde(rename = "hello")]
    Hello(HelloPayload),
    #[serde(rename = "client.update")]
    ClientUpdate(ClientUpdatePayload),
    #[serde(rename = "node.event")]
    NodeEvent(StimulusInput),
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "pong")]
    Pong,
}

impl ClientControlMessage {
    /// The full wire frame for this message, with an optional correlation id.
    pub fn to_envelope(&self, id: Option<String>) -> anyhow::Result<RawEnvelope> {
        envelope_of(self, id)
    }

    /// Decodes a wire frame, rejecting unsupported versions with a typed
    /// [`EnvelopeError`](crate::envelope::EnvelopeError).
    pub fn from_envelope(env: RawEnvelope) -> anyhow::Result<Self> {
        message_from_envelope(env)
    }
}

/// The host's answer to `hello`: a fresh session id of its own, and the
/// protocol versions this host speaks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WelcomePayload {
    pub session_id: String,
    pub supported_versions: Vec<u32>,
}

/// The typed error both transports return: a stable machine-readable
/// `reason`, a developer-facing `message` (never credentials or private
/// memory), and optional extra context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ErrorPayload {
    pub reason: ErrorReason,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_versions: Option<Vec<u32>>,
}

/// The one reply the host returns for every client frame that carries an
/// `id` (`docs/api.md` section 3-1, 返事（`reply`）). `ok` says whether the
/// host accepted the frame, and `error` uses the same shape as the HTTP error
/// format. The outcome of the turn or work itself arrives as its own
/// events, never here. A frame sent without an `id` gets no reply, and
/// `hello` is answered with `welcome` instead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ReplyPayload {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
}

impl ReplyPayload {
    /// The accepted reply: the host took the frame.
    pub fn ok() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }

    /// The refused reply, carrying the typed [`ErrorPayload`].
    pub fn err(error: ErrorPayload) -> Self {
        Self {
            ok: false,
            error: Some(error),
        }
    }
}

/// One companion as the host knows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CompanionState {
    pub companion_id: CompanionId,
    pub name: String,
    pub revision: u64,
}

/// One connected presence and the companions currently placed on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PresenceState {
    pub client_id: ClientId,
    pub label: String,
    #[serde(default)]
    pub roles: Vec<ClientRole>,
    #[serde(default)]
    pub active_companion_ids: Vec<CompanionId>,
    pub connected: bool,
}

/// One paired node and whether it may take calls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NodeState {
    pub client_id: ClientId,
    pub label: String,
    pub enabled: bool,
    pub connected: bool,
    pub revision: u64,
}

/// The phase a dialogue turn is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    Thinking,
    Speaking,
    Completed,
    Stopped,
    Failed,
}

/// Why a turn failed, and the text that was retracted with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TurnFailure {
    pub reason: ErrorReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retracted_text: Option<String>,
}

/// One turn still in flight, with the output confirmed so far.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ActiveTurnState {
    pub companion_id: CompanionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_utterance_id: Option<UtteranceId>,
    pub phase: TurnPhase,
    #[serde(default)]
    pub buffered_text: String,
}

/// The full host state a freshly connected client receives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StateSnapshotPayload {
    pub host_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_message_id: Option<MessageId>,
    /// Moves on whenever messages disappear, so a client that missed one
    /// knows to read its history again.
    pub history_epoch: u64,
    #[serde(default)]
    pub companions: Vec<CompanionState>,
    #[serde(default)]
    pub presences: Vec<PresenceState>,
    #[serde(default)]
    pub nodes: Vec<NodeState>,
    #[serde(default)]
    pub active_turns: Vec<ActiveTurnState>,
}

/// A saved provider connection. Values of `secret` setting fields are
/// redacted to `null`; the keychain keeps the real ones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ConnectionRecordView {
    pub connection_id: ConnectionId,
    pub display_name: String,
    pub provider: PluginId,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// One model assignment: which connection and model fill a slot (the
/// defaults, the decision model, or a plugin-declared slot), with the usage
/// settings such as `context_length`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ModelAssignmentEntry {
    pub slot: String,
    pub connection_id: ConnectionId,
    pub model: String,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// One host plugin's saved state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PluginSettingsView {
    pub plugin_id: PluginId,
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// The last probe result of a connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ConnectionCheckView {
    pub connection_id: ConnectionId,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub checked_at: String,
}

/// The settings a presence receives after a snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StateSettingsPayload {
    #[serde(default)]
    pub connections: Vec<ConnectionRecordView>,
    #[serde(default)]
    pub model_assignments: Vec<ModelAssignmentEntry>,
    #[serde(default)]
    pub plugins: Vec<PluginSettingsView>,
    #[serde(default)]
    pub last_checks: Vec<ConnectionCheckView>,
}

/// A turn's phase change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TurnStatePayload {
    pub companion_id: CompanionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_utterance_id: Option<UtteranceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_client_id: Option<ClientId>,
    pub phase: TurnPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<TurnFailure>,
}

/// One piece of streamed display text, or a `cleared` mark that resets it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TurnDeltaPayload {
    pub companion_id: CompanionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_utterance_id: Option<UtteranceId>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub cleared: bool,
}

/// Body expressions the presence plays.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TurnExpressionPayload {
    pub companion_id: CompanionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_utterance_id: Option<UtteranceId>,
    #[serde(default)]
    pub expressions: Vec<Expression>,
}

/// The heading of what started a turn that did not begin with the person's
/// own words — a schedule, a work report — shown above the companion's
/// message (`docs/api.md` section 3-5). The full cause stays in the turn
/// record; this normalized label serves both the per-character continuous
/// view and the parallel cross-device UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MessageCause {
    pub kind: StimulusKind,
    pub label: String,
}

/// How the person's message reached the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageInput {
    Typed,
    Voice,
}

/// One confirmed message, the normalized payload both the live stream and
/// `GET /v1/history` use.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ChatMessagePayload {
    pub id: MessageId,
    pub seq: u64,
    pub speaker_kind: SpeakerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// The heading when something other than the person's own words caused
    /// the turn that produced this message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<MessageCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_utterance_id: Option<UtteranceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_client_id: Option<ClientId>,
    #[serde(default)]
    pub witness_companion_ids: Vec<CompanionId>,
    /// How the person's message reached the host, when the speaker is the
    /// person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<MessageInput>,
    pub text: String,
    /// The UTF-8 text attachments the message carries.
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// Whether the person interrupted the turn that produced this message.
    #[serde(default)]
    pub interrupted: bool,
    /// RFC 3339 timestamp.
    pub created_at: String,
}

/// Every frame the host can send on the Control WS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", content = "payload")]
pub enum ServerControlMessage {
    #[serde(rename = "welcome")]
    Welcome(WelcomePayload),
    #[serde(rename = "error")]
    Error(ErrorPayload),
    /// The one answer to a client frame that carried an `id`.
    #[serde(rename = "reply")]
    Reply(ReplyPayload),
    #[serde(rename = "state.snapshot")]
    StateSnapshot(Box<StateSnapshotPayload>),
    #[serde(rename = "state.settings")]
    StateSettings(Box<StateSettingsPayload>),
    #[serde(rename = "state.companions")]
    StateCompanions { companions: Vec<CompanionState> },
    #[serde(rename = "state.presences")]
    StatePresences { presences: Vec<PresenceState> },
    #[serde(rename = "state.nodes")]
    StateNodes { nodes: Vec<NodeState> },
    #[serde(rename = "turn.state")]
    TurnState(TurnStatePayload),
    #[serde(rename = "turn.delta")]
    TurnDelta(TurnDeltaPayload),
    #[serde(rename = "turn.expression")]
    TurnExpression(TurnExpressionPayload),
    #[serde(rename = "chat.message")]
    ChatMessage(ChatMessagePayload),
    #[serde(rename = "history.erased")]
    HistoryErased {
        /// `None` means every companion's history was erased; the `null` is
        /// written explicitly because it carries that meaning.
        #[serde(default)]
        companion_id: Option<CompanionId>,
    },
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "pong")]
    Pong,
}

impl ServerControlMessage {
    /// The full wire frame for this message, with an optional correlation id.
    pub fn to_envelope(&self, id: Option<String>) -> anyhow::Result<RawEnvelope> {
        envelope_of(self, id)
    }

    /// Decodes a wire frame, rejecting unsupported versions with a typed
    /// [`EnvelopeError`](crate::envelope::EnvelopeError).
    pub fn from_envelope(env: RawEnvelope) -> anyhow::Result<Self> {
        message_from_envelope(env)
    }
}

/// One full Control WS frame a client sends: the envelope version, an
/// optional correlation id, and the message flattened beside them, so the
/// JSON is exactly `{ "v", "id"?, "type", "payload"? }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ClientControlFrame {
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub message: ClientControlMessage,
}

/// One full Control WS frame the host sends: the envelope version, an
/// optional correlation id, and the message flattened beside them, so the
/// JSON is exactly `{ "v", "id"?, "type", "payload"? }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ServerControlFrame {
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(flatten)]
    pub message: ServerControlMessage,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::EnvelopeError;
    use ene_domain::expression::ExpressionKind;
    use serde_json::json;

    fn hello_payload() -> HelloPayload {
        HelloPayload {
            auth: Some(HelloAuth {
                token: "secret".to_owned(),
            }),
            client_id: ClientId::from("desk-main-01"),
            label: "My Windows PC".to_owned(),
            presence: Some(PresenceCaps {
                body: Some(BodyCatalog {
                    expressions: vec!["neutral".to_owned()],
                    looks: vec!["user".to_owned()],
                    ..BodyCatalog::default()
                }),
            }),
            node: Some(NodeCaps {}),
        }
    }

    fn chat_message(input: Option<MessageInput>) -> ChatMessagePayload {
        ChatMessagePayload {
            id: MessageId::from("msg_01J"),
            seq: 42,
            speaker_kind: SpeakerKind::User,
            companion_id: None,
            speaker_name: None,
            turn_id: Some(TurnId::from("turn_01J")),
            cause: None,
            origin_utterance_id: Some(UtteranceId::from("utt_01J")),
            origin_client_id: Some(ClientId::from("desk-main-01")),
            witness_companion_ids: vec![CompanionId::from("ene")],
            input,
            text: "hello".to_owned(),
            attachments: Vec::new(),
            interrupted: false,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    fn snapshot_payload() -> StateSnapshotPayload {
        StateSnapshotPayload {
            host_version: 12,
            latest_message_id: Some(MessageId::from("msg_01J")),
            history_epoch: 1_700_000_000_000,
            companions: vec![CompanionState {
                companion_id: CompanionId::from("ene"),
                name: "エネ".to_owned(),
                revision: 3,
            }],
            presences: vec![PresenceState {
                client_id: ClientId::from("desk-main-01"),
                label: "My Windows PC".to_owned(),
                roles: vec![ClientRole::Presence, ClientRole::Node],
                active_companion_ids: vec![CompanionId::from("ene")],
                connected: true,
            }],
            nodes: vec![NodeState {
                client_id: ClientId::from("desk-main-01"),
                label: "My Windows PC".to_owned(),
                enabled: true,
                connected: true,
                revision: 5,
            }],
            active_turns: vec![ActiveTurnState {
                companion_id: CompanionId::from("ene"),
                turn_id: TurnId::from("turn_01J"),
                origin_utterance_id: Some(UtteranceId::from("utt_01J")),
                phase: TurnPhase::Speaking,
                buffered_text: "えっ、".to_owned(),
            }],
        }
    }

    #[test]
    fn client_frames_match_the_doc_shape() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::to_value(ClientControlMessage::Hello(hello_payload()))?,
            json!({
                "type": "hello",
                "payload": {
                    "auth": { "token": "secret" },
                    "client_id": "desk-main-01",
                    "label": "My Windows PC",
                    "presence": { "body": {
                        "expressions": ["neutral"], "motions": [],
                        "looks": ["user"], "effects": []
                    } },
                    "node": {}
                }
            })
        );
        // The node event flattens its kind-specific input beside the kind.
        let node_event = ClientControlMessage::NodeEvent(StimulusInput {
            urgency: Urgency::DropIfBusy,
            target_companion_id: Some(CompanionId::from("ene")),
            text: Some("hello".to_owned()),
            blob_ids: Vec::new(),
            local_only: true,
            app: None,
        });
        assert_eq!(
            serde_json::to_value(node_event)?,
            json!({
                "type": "node.event",
                "payload": {
                    "urgency": "drop_if_busy",
                    "target_companion_id": "ene",
                    "text": "hello",
                    "blob_ids": [],
                    "local_only": true
                }
            })
        );
        Ok(())
    }

    #[test]
    fn client_frames_round_trip_through_their_kind() -> anyhow::Result<()> {
        let frames = [
            (
                ClientControlMessage::Hello(hello_payload()),
                "hello".to_owned(),
            ),
            (
                ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                    label: Some("Renamed".to_owned()),
                    ..ClientUpdatePayload::default()
                }),
                "client.update".to_owned(),
            ),
            (ClientControlMessage::Ping, "ping".to_owned()),
        ];
        for (message, kind) in frames {
            let envelope = message.to_envelope(Some("msg_1".to_owned()))?;
            assert_eq!(envelope.kind, kind);
            assert_eq!(envelope.id.as_deref(), Some("msg_1"));
            let decoded = ClientControlMessage::from_envelope(envelope)?;
            assert_eq!(decoded, message, "{kind}");
        }
        Ok(())
    }

    #[test]
    fn server_frames_round_trip_through_their_kind() -> anyhow::Result<()> {
        let snapshot = snapshot_payload();
        let frames = [
            (
                ServerControlMessage::Welcome(WelcomePayload {
                    session_id: "sess_1".to_owned(),
                    supported_versions: vec![1],
                }),
                "welcome",
            ),
            (
                ServerControlMessage::Error(ErrorPayload {
                    reason: ErrorReason::UnsupportedVersion,
                    message: "bad version".to_owned(),
                    field: None,
                    supported_versions: Some(vec![1]),
                }),
                "error",
            ),
            (
                ServerControlMessage::Reply(ReplyPayload::err(ErrorPayload {
                    reason: ErrorReason::ChangedElsewhere,
                    message: "changed elsewhere".to_owned(),
                    field: None,
                    supported_versions: None,
                })),
                "reply",
            ),
            (
                ServerControlMessage::StateSnapshot(Box::new(snapshot_payload())),
                "state.snapshot",
            ),
            (
                ServerControlMessage::StateCompanions {
                    companions: snapshot.companions.clone(),
                },
                "state.companions",
            ),
            (
                ServerControlMessage::StatePresences {
                    presences: snapshot.presences.clone(),
                },
                "state.presences",
            ),
            (
                ServerControlMessage::StateNodes {
                    nodes: snapshot.nodes.clone(),
                },
                "state.nodes",
            ),
            (
                ServerControlMessage::StateSettings(Box::new(StateSettingsPayload {
                    connections: vec![ConnectionRecordView {
                        connection_id: ConnectionId::from("conn_1"),
                        display_name: "OpenRouter".to_owned(),
                        provider: PluginId::from("ene.openrouter"),
                        settings: BTreeMap::from([("key".to_owned(), json!(null))]),
                        revision: 2,
                    }],
                    model_assignments: Vec::new(),
                    plugins: Vec::new(),
                    last_checks: Vec::new(),
                })),
                "state.settings",
            ),
            (
                ServerControlMessage::TurnState(TurnStatePayload {
                    companion_id: CompanionId::from("ene"),
                    turn_id: TurnId::from("turn_01J"),
                    origin_utterance_id: Some(UtteranceId::from("utt_01J")),
                    origin_client_id: Some(ClientId::from("desk-main-01")),
                    phase: TurnPhase::Thinking,
                    failure: None,
                }),
                "turn.state",
            ),
            (
                ServerControlMessage::TurnDelta(TurnDeltaPayload {
                    companion_id: CompanionId::from("ene"),
                    turn_id: TurnId::from("turn_01J"),
                    origin_utterance_id: None,
                    text: "えっ、本当！？".to_owned(),
                    cleared: false,
                }),
                "turn.delta",
            ),
            (
                ServerControlMessage::TurnExpression(TurnExpressionPayload {
                    companion_id: CompanionId::from("ene"),
                    turn_id: TurnId::from("turn_01J"),
                    origin_utterance_id: None,
                    expressions: vec![Expression {
                        kind: ExpressionKind::Expr,
                        name: "surprised".to_owned(),
                        params: BTreeMap::new(),
                    }],
                }),
                "turn.expression",
            ),
            (
                ServerControlMessage::ChatMessage(chat_message(None)),
                "chat.message",
            ),
            (
                ServerControlMessage::HistoryErased { companion_id: None },
                "history.erased",
            ),
            (ServerControlMessage::Pong, "pong"),
        ];
        for (message, kind) in frames {
            let envelope = message.to_envelope(None)?;
            assert_eq!(envelope.kind, kind);
            let decoded = ServerControlMessage::from_envelope(envelope)?;
            assert_eq!(decoded, message, "{kind}");
        }
        Ok(())
    }

    #[test]
    fn reply_and_chat_message_match_the_doc_shape() -> anyhow::Result<()> {
        let ok = ServerControlMessage::Reply(ReplyPayload::ok()).to_envelope(None)?;
        assert_eq!(
            serde_json::to_value(&ok)?,
            json!({ "v": 1, "type": "reply", "payload": { "ok": true } })
        );

        let refused = ServerControlMessage::Reply(ReplyPayload::err(ErrorPayload {
            reason: ErrorReason::ChangedElsewhere,
            message: "...".to_owned(),
            field: None,
            supported_versions: None,
        }));
        assert_eq!(
            serde_json::to_value(refused.to_envelope(Some("m".to_owned()))?)?,
            json!({
                "v": 1, "type": "reply", "id": "m",
                "payload": {
                    "ok": false,
                    "error": { "reason": "changed_elsewhere", "message": "..." }
                }
            })
        );

        // An absent optional part is skipped and comes back as `None`.
        let user = chat_message(Some(MessageInput::Voice));
        let value = serde_json::to_value(ServerControlMessage::ChatMessage(user.clone()))?;
        assert_eq!(value["payload"]["input"], json!("voice"));
        assert!(value["payload"].get("cause").is_none());
        assert_eq!(
            serde_json::from_value::<ServerControlMessage>(value)?,
            ServerControlMessage::ChatMessage(user)
        );

        // A companion message carries the cause and the interruption.
        let companion = ChatMessagePayload {
            speaker_kind: SpeakerKind::Companion,
            companion_id: Some(CompanionId::from("ene")),
            cause: Some(MessageCause {
                kind: StimulusKind::ScheduleDue,
                label: "予定：水やり".to_owned(),
            }),
            interrupted: true,
            ..chat_message(None)
        };
        let value = serde_json::to_value(&companion)?;
        assert_eq!(
            value["cause"],
            json!({ "kind": "schedule.due", "label": "予定：水やり" })
        );
        assert_eq!(value["interrupted"], json!(true));
        assert!(value.get("input").is_none());
        assert_eq!(
            serde_json::from_value::<ChatMessagePayload>(value)?,
            companion
        );
        Ok(())
    }

    #[test]
    fn unsupported_versions_and_unknown_kinds_are_rejected() {
        let frame = |v, kind: &str| RawEnvelope {
            v,
            kind: kind.to_owned(),
            id: None,
            payload: serde_json::Value::Null,
        };
        let error = ClientControlMessage::from_envelope(frame(2, "ping")).unwrap_err();
        assert_eq!(
            error.downcast_ref::<EnvelopeError>(),
            Some(&EnvelopeError::UnsupportedVersion {
                found: 2,
                supported: &[1],
            })
        );
        assert!(ServerControlMessage::from_envelope(frame(1, "nope")).is_err());
    }

    /// The frame JSON and the envelope JSON of the same message, with the one
    /// allowed difference normalized: [`RawEnvelope`] writes an explicit
    /// `"payload": null` for unit variants, the flattened frame omits the key.
    fn normalized_envelope_json(envelope: &RawEnvelope) -> anyhow::Result<serde_json::Value> {
        let mut value = serde_json::to_value(envelope)?;
        if let Some(object) = value.as_object_mut()
            && object.get("payload") == Some(&serde_json::Value::Null)
        {
            object.remove("payload");
        }
        Ok(value)
    }

    #[test]
    fn client_frames_are_exactly_the_envelope_wire_json() -> anyhow::Result<()> {
        let frames = [
            (
                ClientControlFrame {
                    v: 1,
                    id: Some("m1".to_owned()),
                    message: ClientControlMessage::Hello(hello_payload()),
                },
                "hello",
            ),
            (
                ClientControlFrame {
                    v: 1,
                    id: None,
                    message: ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                        label: Some("Renamed".to_owned()),
                        ..ClientUpdatePayload::default()
                    }),
                },
                "client.update",
            ),
            (
                ClientControlFrame {
                    v: 1,
                    id: Some("m2".to_owned()),
                    message: ClientControlMessage::NodeEvent(StimulusInput {
                        urgency: Urgency::DropIfBusy,
                        target_companion_id: Some(CompanionId::from("ene")),
                        text: Some("hello".to_owned()),
                        blob_ids: Vec::new(),
                        local_only: true,
                        app: None,
                    }),
                },
                "node.event",
            ),
            (
                ClientControlFrame {
                    v: 1,
                    id: None,
                    message: ClientControlMessage::Ping,
                },
                "ping",
            ),
            (
                ClientControlFrame {
                    v: 1,
                    id: None,
                    message: ClientControlMessage::Pong,
                },
                "pong",
            ),
        ];
        for (frame, kind) in frames {
            // The exact wire shape: { "v", "id"?, "type", "payload"? }.
            let value = serde_json::to_value(&frame)?;
            assert_eq!(value["v"], json!(1), "{kind}");
            assert_eq!(value["type"], json!(kind), "{kind}");
            assert_eq!(value.get("id").is_some(), frame.id.is_some(), "{kind}");
            // Round-trip through the frame type itself.
            assert_eq!(
                serde_json::from_value::<ClientControlFrame>(value.clone())?,
                frame,
                "{kind} frame round-trip"
            );

            // Wire equivalence with the envelope helpers, both directions.
            let envelope = frame.message.to_envelope(frame.id.clone())?;
            assert_eq!(
                value,
                normalized_envelope_json(&envelope)?,
                "{kind} frame JSON vs envelope JSON"
            );
            assert_eq!(
                ClientControlMessage::from_envelope(envelope)?,
                frame.message,
                "{kind} envelope round-trip"
            );
            let decoded_envelope: RawEnvelope = serde_json::from_value(value)?;
            assert_eq!(
                ClientControlMessage::from_envelope(decoded_envelope)?,
                frame.message,
                "{kind} frame JSON read as an envelope"
            );
            // An envelope JSON (explicit null payload included) also reads as
            // a frame.
            let envelope_value =
                serde_json::to_value(frame.message.to_envelope(frame.id.clone())?)?;
            assert_eq!(
                serde_json::from_value::<ClientControlFrame>(envelope_value)?.message,
                frame.message,
                "{kind} envelope JSON read as a frame"
            );
        }
        Ok(())
    }

    #[test]
    fn server_frames_are_exactly_the_envelope_wire_json() -> anyhow::Result<()> {
        let snapshot = snapshot_payload();
        let frames = [
            (
                ServerControlFrame {
                    v: 1,
                    id: None,
                    message: ServerControlMessage::Welcome(WelcomePayload {
                        session_id: "sess_1".to_owned(),
                        supported_versions: vec![1],
                    }),
                },
                "welcome",
            ),
            (
                ServerControlFrame {
                    v: 1,
                    id: Some("m1".to_owned()),
                    message: ServerControlMessage::Reply(ReplyPayload::ok()),
                },
                "reply",
            ),
            (
                ServerControlFrame {
                    v: 1,
                    id: None,
                    message: ServerControlMessage::StateSnapshot(Box::new(snapshot_payload())),
                },
                "state.snapshot",
            ),
            (
                ServerControlFrame {
                    v: 1,
                    id: None,
                    message: ServerControlMessage::StateCompanions {
                        companions: snapshot.companions.clone(),
                    },
                },
                "state.companions",
            ),
            (
                ServerControlFrame {
                    v: 1,
                    id: None,
                    message: ServerControlMessage::ChatMessage(chat_message(None)),
                },
                "chat.message",
            ),
            (
                ServerControlFrame {
                    v: 1,
                    id: None,
                    message: ServerControlMessage::HistoryErased { companion_id: None },
                },
                "history.erased",
            ),
            (
                ServerControlFrame {
                    v: 1,
                    id: None,
                    message: ServerControlMessage::Ping,
                },
                "ping",
            ),
            (
                ServerControlFrame {
                    v: 1,
                    id: None,
                    message: ServerControlMessage::Pong,
                },
                "pong",
            ),
        ];
        for (frame, kind) in frames {
            let value = serde_json::to_value(&frame)?;
            assert_eq!(value["v"], json!(1), "{kind}");
            assert_eq!(value["type"], json!(kind), "{kind}");
            assert_eq!(value.get("id").is_some(), frame.id.is_some(), "{kind}");
            assert_eq!(
                serde_json::from_value::<ServerControlFrame>(value.clone())?,
                frame,
                "{kind} frame round-trip"
            );

            let envelope = frame.message.to_envelope(frame.id.clone())?;
            assert_eq!(
                value,
                normalized_envelope_json(&envelope)?,
                "{kind} frame JSON vs envelope JSON"
            );
            assert_eq!(
                ServerControlMessage::from_envelope(envelope)?,
                frame.message,
                "{kind} envelope round-trip"
            );
            let decoded_envelope: RawEnvelope = serde_json::from_value(value)?;
            assert_eq!(
                ServerControlMessage::from_envelope(decoded_envelope)?,
                frame.message,
                "{kind} frame JSON read as an envelope"
            );
            let envelope_value =
                serde_json::to_value(frame.message.to_envelope(frame.id.clone())?)?;
            assert_eq!(
                serde_json::from_value::<ServerControlFrame>(envelope_value)?.message,
                frame.message,
                "{kind} envelope JSON read as a frame"
            );
        }
        Ok(())
    }
}
