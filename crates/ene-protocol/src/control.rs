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
//! type. Domain concepts (`ToolDef`, `StimulusKind`, `InteractionRequest`,
//! `Expression`, the id newtypes) come from `ene-domain` directly.

use crate::envelope::{RawEnvelope, envelope_of, message_from_envelope};
use ene_domain::expression::Expression;
use ene_domain::id::{
    BlobId, CallId, ClientId, CompanionId, ConnectionId, InteractionId, MessageId, PluginId,
    TurnId, UtteranceId, WatchId, WorkSessionId,
};
use ene_domain::safety::{Attachment, CallScope, InteractionRequest, StimulusKind};
use ene_domain::types::{
    BodyCatalog, ClientRole, ErrorReason, LocalizedText, SpeakerKind, ToolDef, Urgency, WorkOrigin,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The bearer token a `hello` carries when the HTTP upgrade did not
/// authenticate the connection already.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HelloAuth {
    pub token: String,
}

/// The audio a presence can capture and play.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PresenceAudioCaps {
    pub input: bool,
    pub output: bool,
    pub interruptible: bool,
}

/// What a presence declares in `hello.presence`: its audio, whether it shows
/// confirmation cards, and the body expression catalog it can play.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PresenceCaps {
    pub audio: PresenceAudioCaps,
    pub approval_ui: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<BodyCatalog>,
}

/// Where one tool call a node was running, or could not deliver, stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnfinishedCallState {
    Running,
    Completed,
}

/// One tool call a node owes the host a result for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnfinishedCall {
    pub call_id: CallId,
    pub state: UnfinishedCallState,
}

/// What a node declares in `hello.node`: the one-line summary the dialogue
/// head sees, its tools, and the calls it still owes results for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct NodeCaps {
    pub summary: String,
    pub tools: Vec<ToolDef>,
    pub unfinished: Vec<UnfinishedCall>,
}

/// The first frame a client sends on a Control WS connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HelloPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<HelloAuth>,
    pub client_id: ClientId,
    pub label: String,
    #[serde(default)]
    pub watch_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceCaps>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeCaps>,
}

/// A re-declaration of what a connected client is, on the same connection.
/// `presence`, `node` and `watch_kinds` are full replacements, not partial
/// patches: the client sends each whole value, not just the changed parts,
/// and the host replaces the stored declaration wholesale. An absent or
/// `null` field leaves the current declaration unchanged.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ClientUpdatePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch_kinds: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceCaps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeCaps>,
}

/// What a touch, an observation or a node event carries. The host sets the
/// kind from the entrance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StimulusInput {
    pub urgency: Urgency,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_companion_id: Option<CompanionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub watch_ids: Vec<WatchId>,
    #[serde(default)]
    pub blob_ids: Vec<BlobId>,
    #[serde(default)]
    pub local_only: bool,
    /// The application this observation is about, when the device names one:
    /// the host keeps it as the stimulus' `app` metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

/// How a node tool call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NodeCallOutcome {
    Completed,
    Failed,
    Cancelled,
}

/// One content item of a node tool result, MCP `CallToolResult`-compatible
/// (`docs/api.md` section 3-7): plain text, or a blob the node registered
/// through `POST /v1/blobs` beforehand.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeResultContent {
    Text {
        text: String,
    },
    Blob {
        blob_id: BlobId,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// The result a node returns for a tool call, MCP `CallToolResult`-compatible
/// (`docs/api.md` section 3-7).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeToolResult {
    #[serde(default)]
    pub content: Vec<NodeResultContent>,
    #[serde(rename = "isError", default)]
    pub is_error: bool,
}

impl NodeToolResult {
    /// A completed result whose content is one text item.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![NodeResultContent::Text { text: text.into() }],
            is_error: false,
        }
    }

    /// A failed result whose content is one text item.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            content: vec![NodeResultContent::Text { text: text.into() }],
            is_error: true,
        }
    }

    /// The text items joined with newlines, in order.
    pub fn text_content(&self) -> String {
        self.content
            .iter()
            .filter_map(|item| match item {
                NodeResultContent::Text { text } => Some(text.as_str()),
                NodeResultContent::Blob { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The ids of the blob items, in order.
    pub fn blob_ids(&self) -> Vec<BlobId> {
        self.content
            .iter()
            .filter_map(|item| match item {
                NodeResultContent::Text { .. } => None,
                NodeResultContent::Blob { blob_id, .. } => Some(blob_id.clone()),
            })
            .collect()
    }
}

/// Every frame a client can send on the Control WS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "payload")]
pub enum ClientControlMessage {
    #[serde(rename = "hello")]
    Hello(HelloPayload),
    #[serde(rename = "client.update")]
    ClientUpdate(ClientUpdatePayload),
    #[serde(rename = "node.event")]
    NodeEvent(StimulusInput),
    #[serde(rename = "node.result")]
    NodeResult {
        call_id: CallId,
        outcome: NodeCallOutcome,
        result: NodeToolResult,
    },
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

/// The host's answer to `hello`: a fresh session id, which a Voice WS names,
/// and the protocol versions this host speaks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WelcomePayload {
    pub session_id: String,
    pub supported_versions: Vec<u32>,
}

/// The typed error both transports return: a stable machine-readable
/// `reason`, a developer-facing `message` (never credentials or private
/// memory), and optional extra context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CompanionState {
    pub companion_id: CompanionId,
    pub name: String,
    pub revision: u64,
}

/// One connected presence and the companions currently placed on it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NodeState {
    pub client_id: ClientId,
    pub label: String,
    pub summary: String,
    pub enabled: bool,
    pub connected: bool,
    pub revision: u64,
}

/// The summary of one parallel work session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkSessionSummary {
    pub session_id: WorkSessionId,
    pub title: String,
    pub origin: WorkOrigin,
    pub waiting_for_interaction: bool,
}

/// What an unread notice is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnreadNoticeKind {
    WorkCompleted,
    InteractionPending,
}

/// A report or pending confirmation that piled up while the person was away.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnreadNotice {
    pub kind: UnreadNoticeKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<WorkSessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_id: Option<InteractionId>,
}

/// The phase a dialogue turn is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    Thinking,
    Speaking,
    Completed,
    Stopped,
    Failed,
}

/// Why a turn failed, and the text that was retracted with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnFailure {
    pub reason: ErrorReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retracted_text: Option<String>,
}

/// One turn still in flight, with the output confirmed so far.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActiveTurnState {
    pub companion_id: CompanionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_utterance_id: Option<UtteranceId>,
    pub phase: TurnPhase,
    #[serde(default)]
    pub buffered_text: String,
}

/// How a presence shows a confirmation card (`docs/api.md` section 3-6):
/// opened in full, or as a badge marking the pending confirmation only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InteractionDisplay {
    /// Open the card.
    #[default]
    Open,
    /// Show only a badge.
    Badge,
}

/// A confirmation card as a presence shows it. The request itself is the
/// domain [`InteractionRequest`], flattened so the card's fields sit at the
/// top level of the payload; `scope` is the domain [`CallScope`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InteractionOpenPayload {
    pub interaction_id: InteractionId,
    #[serde(default)]
    pub display: InteractionDisplay,
    pub companion_id: CompanionId,
    pub scope: CallScope,
    #[serde(flatten)]
    pub request: InteractionRequest,
}

/// Why an interaction closed without (or after) an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InteractionCloseReason {
    Answered,
    Cancelled,
    Expired,
}

/// The full host state a freshly connected client receives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_floor_client_id: Option<ClientId>,
    #[serde(default)]
    pub nodes: Vec<NodeState>,
    #[serde(default)]
    pub work_sessions: Vec<WorkSessionSummary>,
    #[serde(default)]
    pub unread_notices: Vec<UnreadNotice>,
    #[serde(default)]
    pub interactions: Vec<InteractionOpenPayload>,
    #[serde(default)]
    pub active_turns: Vec<ActiveTurnState>,
}

/// A saved provider connection. Values of `secret` setting fields are
/// redacted to `null`; the keychain keeps the real ones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelAssignmentEntry {
    pub slot: String,
    pub connection_id: ConnectionId,
    pub model: String,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// One host plugin's saved state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginSettingsView {
    pub plugin_id: PluginId,
    pub enabled: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    pub revision: u64,
}

/// The last probe result of a connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConnectionCheckView {
    pub connection_id: ConnectionId,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub checked_at: String,
}

/// A named bundle of model assignments.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ModelPresetView {
    pub preset_id: String,
    pub label: LocalizedText,
    #[serde(default)]
    pub assignments: Vec<ModelAssignmentEntry>,
    pub revision: u64,
}

/// The settings a presence receives after a snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StateSettingsPayload {
    #[serde(default)]
    pub connections: Vec<ConnectionRecordView>,
    #[serde(default)]
    pub model_assignments: Vec<ModelAssignmentEntry>,
    #[serde(default)]
    pub plugins: Vec<PluginSettingsView>,
    #[serde(default)]
    pub last_checks: Vec<ConnectionCheckView>,
    #[serde(default)]
    pub presets: Vec<ModelPresetView>,
}

/// A turn's phase change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

/// Body expressions to play while the voice is off.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MessageCause {
    pub kind: StimulusKind,
    pub label: String,
}

/// How the person's message reached the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageInput {
    Typed,
    Voice,
}

/// One confirmed message, the normalized payload both the live stream and
/// `GET /v1/history` use.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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

/// A tool call the host sends to a node (`docs/api.md` section 3-7): the
/// `name` and `arguments` are MCP `CallToolRequestParam`-compatible.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NodeInvokePayload {
    pub call_id: CallId,
    pub companion_id: CompanionId,
    #[serde(alias = "tool")]
    pub name: String,
    pub arguments: serde_json::Value,
    #[serde(default)]
    pub readable_blob_ids: Vec<BlobId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
}

/// The filter of a watch rule: which field of the event to match, and the
/// pattern it must match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WatchFilter {
    #[serde(rename = "match")]
    pub match_key: String,
    pub pattern: String,
}

/// One watch rule the host asks a client to keep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WatchRule {
    pub watch_id: WatchId,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<WatchFilter>,
}

/// Every frame the host can send on the Control WS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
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
    StatePresences {
        presences: Vec<PresenceState>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice_floor_client_id: Option<ClientId>,
    },
    #[serde(rename = "state.nodes")]
    StateNodes { nodes: Vec<NodeState> },
    #[serde(rename = "state.work_sessions")]
    StateWorkSessions {
        work_sessions: Vec<WorkSessionSummary>,
    },
    #[serde(rename = "state.guard")]
    StateGuard { interaction_pending: bool },
    #[serde(rename = "turn.state")]
    TurnState(TurnStatePayload),
    #[serde(rename = "turn.delta")]
    TurnDelta(TurnDeltaPayload),
    #[serde(rename = "turn.expression")]
    TurnExpression(TurnExpressionPayload),
    #[serde(rename = "chat.message")]
    ChatMessage(ChatMessagePayload),
    #[serde(rename = "interaction.open")]
    InteractionOpen(InteractionOpenPayload),
    #[serde(rename = "interaction.closed")]
    InteractionClosed {
        interaction_id: InteractionId,
        reason: InteractionCloseReason,
    },
    #[serde(rename = "node.invoke")]
    NodeInvoke(NodeInvokePayload),
    #[serde(rename = "node.cancel")]
    NodeCancel { call_id: CallId },
    #[serde(rename = "watch.set")]
    WatchSet { rules: Vec<WatchRule> },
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::EnvelopeError;
    use ene_domain::id::CompanionId;
    use ene_domain::safety::{Answerer, InteractionChoice, InteractionChoiceStyle};
    use ene_domain::types::{LocalizedText, Risk};
    use serde_json::json;

    fn round_trip_client(message: &ClientControlMessage, kind: &str) -> anyhow::Result<()> {
        let envelope = message.to_envelope(Some("msg_1".to_owned()))?;
        assert_eq!(envelope.v, 1);
        assert_eq!(envelope.kind, kind);
        assert_eq!(envelope.id.as_deref(), Some("msg_1"));
        let text = serde_json::to_string(&envelope)?;
        let parsed: RawEnvelope = serde_json::from_str(&text)?;
        let decoded = ClientControlMessage::from_envelope(parsed)?;
        assert_eq!(&decoded, message);
        Ok(())
    }

    fn round_trip_server(message: &ServerControlMessage, kind: &str) -> anyhow::Result<()> {
        let envelope = message.to_envelope(None)?;
        assert_eq!(envelope.v, 1);
        assert_eq!(envelope.kind, kind);
        assert_eq!(envelope.id, None);
        let text = serde_json::to_string(&envelope)?;
        let parsed: RawEnvelope = serde_json::from_str(&text)?;
        let decoded = ServerControlMessage::from_envelope(parsed)?;
        assert_eq!(&decoded, message);
        Ok(())
    }

    fn hello_payload() -> HelloPayload {
        HelloPayload {
            auth: Some(HelloAuth {
                token: "secret".to_owned(),
            }),
            client_id: ClientId::from("desk-main-01"),
            label: "My Windows PC".to_owned(),
            watch_kinds: vec!["window.focus".to_owned()],
            presence: Some(PresenceCaps {
                audio: PresenceAudioCaps {
                    input: true,
                    output: true,
                    interruptible: true,
                },
                approval_ui: true,
                body: Some(BodyCatalog {
                    expressions: vec!["neutral".to_owned(), "happy".to_owned()],
                    motions: Vec::new(),
                    looks: vec!["user".to_owned()],
                    effects: Vec::new(),
                }),
            }),
            node: Some(NodeCaps {
                summary: "Windows desktop workspace & screen control".to_owned(),
                tools: vec![ToolDef {
                    name: "workspace.read".to_owned(),
                    title: LocalizedText::Plain("ファイルを読み取る".to_owned()),
                    description: "Read a UTF-8 text file in the configured workspace.".to_owned(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { "path": { "type": "string" } },
                        "required": ["path"]
                    }),
                    exposure: ene_domain::types::ToolExposure::Work,
                    risk: Risk::ReadOnly,
                    annotations: None,
                    command: false,
                    external_io: false,
                    timeout_ms: None,
                    subjects: vec![ene_domain::types::ToolSubject {
                        argument: "path".to_owned(),
                        kind: "path".to_owned(),
                    }],
                    immediate: false,
                }],
                unfinished: vec![UnfinishedCall {
                    call_id: CallId::from("call_01J"),
                    state: UnfinishedCallState::Running,
                }],
            }),
        }
    }

    #[test]
    fn hello_matches_the_doc_shape() -> anyhow::Result<()> {
        let value = serde_json::to_value(hello_payload())?;
        assert_eq!(
            value,
            json!({
                "auth": { "token": "secret" },
                "client_id": "desk-main-01",
                "label": "My Windows PC",
                "watch_kinds": ["window.focus"],
                "presence": {
                    "audio": { "input": true, "output": true, "interruptible": true },
                    "approval_ui": true,
                    "body": {
                        "expressions": ["neutral", "happy"],
                        "motions": [],
                        "looks": ["user"],
                        "effects": []
                    }
                },
                "node": {
                    "summary": "Windows desktop workspace & screen control",
                    "tools": [{
                        "name": "workspace.read",
                        "title": "ファイルを読み取る",
                        "description": "Read a UTF-8 text file in the configured workspace.",
                        "input_schema": {
                            "type": "object",
                            "properties": { "path": { "type": "string" } },
                            "required": ["path"]
                        },
                        "exposure": "work",
                        "risk": "read_only",
                        "command": false,
                        "external_io": false,
                        "timeout_ms": null,
                        "subjects": [{ "argument": "path", "kind": "path" }],
                        "immediate": false
                    }],
                    "unfinished": [{ "call_id": "call_01J", "state": "running" }]
                }
            })
        );
        Ok(())
    }

    #[test]
    fn client_frames_round_trip() -> anyhow::Result<()> {
        round_trip_client(&ClientControlMessage::Hello(hello_payload()), "hello")?;
        round_trip_client(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: Some("Renamed".to_owned()),
                ..ClientUpdatePayload::default()
            }),
            "client.update",
        )?;
        round_trip_client(
            &ClientControlMessage::NodeEvent(StimulusInput {
                urgency: Urgency::Queue,
                target_companion_id: Some(CompanionId::from("ene")),
                text: Some("エディターに切り替えた".to_owned()),
                watch_ids: vec![WatchId::from("w_1")],
                blob_ids: vec![BlobId::from("blob_1")],
                local_only: false,
                app: Some("Code".to_owned()),
            }),
            "node.event",
        )?;
        round_trip_client(
            &ClientControlMessage::NodeResult {
                call_id: CallId::from("call_01J"),
                outcome: NodeCallOutcome::Completed,
                result: NodeToolResult::text("done"),
            },
            "node.result",
        )?;
        round_trip_client(&ClientControlMessage::Ping, "ping")?;
        round_trip_client(&ClientControlMessage::Pong, "pong")?;
        Ok(())
    }

    #[test]
    fn node_event_matches_the_doc_shape() -> anyhow::Result<()> {
        let message = ClientControlMessage::NodeEvent(StimulusInput {
            urgency: Urgency::DropIfBusy,
            target_companion_id: Some(CompanionId::from("ene")),
            text: Some("hello".to_owned()),
            watch_ids: vec![WatchId::from("w_1")],
            blob_ids: Vec::new(),
            local_only: true,
            app: None,
        });
        let envelope = message.to_envelope(Some("client_msg_01J".to_owned()))?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "node.event",
                "id": "client_msg_01J",
                "payload": {
                    "urgency": "drop_if_busy",
                    "target_companion_id": "ene",
                    "text": "hello",
                    "watch_ids": ["w_1"],
                    "blob_ids": [],
                    "local_only": true
                }
            })
        );
        Ok(())
    }

    #[test]
    fn node_invoke_and_result_match_the_mcp_shape() -> anyhow::Result<()> {
        // Host -> Node: `name` (MCP `CallToolRequestParam`), with `tool`
        // still accepted as an alias when decoding.
        let invoke = ServerControlMessage::NodeInvoke(NodeInvokePayload {
            call_id: CallId::from("call_01J"),
            companion_id: CompanionId::from("ene"),
            name: "workspace.edit".to_owned(),
            arguments: json!({ "path": "a.txt" }),
            readable_blob_ids: Vec::new(),
            timeout_ms: Some(180_000),
        });
        let envelope = invoke.to_envelope(None)?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "node.invoke",
                "payload": {
                    "call_id": "call_01J",
                    "companion_id": "ene",
                    "name": "workspace.edit",
                    "arguments": { "path": "a.txt" },
                    "readable_blob_ids": [],
                    "timeout_ms": 180000
                }
            })
        );
        let mut aliased = serde_json::to_value(&envelope)?;
        aliased["payload"]
            .as_object_mut()
            .expect("payload is an object")
            .insert("tool".to_owned(), json!("workspace.edit"));
        aliased["payload"]
            .as_object_mut()
            .expect("payload is an object")
            .remove("name");
        let decoded = ServerControlMessage::from_envelope(serde_json::from_value(aliased)?)?;
        assert_eq!(decoded, invoke);

        // Node -> Host: MCP `CallToolResult` content items and `isError`.
        let result = NodeToolResult {
            content: vec![
                NodeResultContent::Text {
                    text: "done".to_owned(),
                },
                NodeResultContent::Blob {
                    blob_id: BlobId::from("blob_1"),
                    mime_type: "image/png".to_owned(),
                },
            ],
            is_error: false,
        };
        assert_eq!(result.text_content(), "done");
        assert_eq!(result.blob_ids(), vec![BlobId::from("blob_1")]);
        assert!(!result.is_error);
        let message = ClientControlMessage::NodeResult {
            call_id: CallId::from("call_01J"),
            outcome: NodeCallOutcome::Completed,
            result: result.clone(),
        };
        let envelope = message.to_envelope(None)?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "node.result",
                "payload": {
                    "call_id": "call_01J",
                    "outcome": "completed",
                    "result": {
                        "content": [
                            { "type": "text", "text": "done" },
                            { "type": "blob", "blob_id": "blob_1", "mimeType": "image/png" }
                        ],
                        "isError": false
                    }
                }
            })
        );
        let decoded = ClientControlMessage::from_envelope(serde_json::from_value(
            serde_json::to_value(&envelope)?,
        )?)?;
        assert_eq!(decoded, message);

        // The convenience constructors and helpers.
        let ok = NodeToolResult::text("fine");
        assert_eq!(ok.text_content(), "fine");
        assert_eq!(ok.blob_ids(), Vec::new());
        assert!(!ok.is_error);
        let err = NodeToolResult::error("boom");
        assert_eq!(err.text_content(), "boom");
        assert!(err.is_error);
        Ok(())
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
            voice_floor_client_id: Some(ClientId::from("desk-main-01")),
            nodes: vec![NodeState {
                client_id: ClientId::from("desk-main-01"),
                label: "My Windows PC".to_owned(),
                summary: "desktop".to_owned(),
                enabled: true,
                connected: true,
                revision: 5,
            }],
            work_sessions: vec![WorkSessionSummary {
                session_id: WorkSessionId::from("ws_01J"),
                title: "整理".to_owned(),
                origin: WorkOrigin::User,
                waiting_for_interaction: true,
            }],
            unread_notices: vec![UnreadNotice {
                kind: UnreadNoticeKind::InteractionPending,
                title: "メールを送信".to_owned(),
                session_id: None,
                interaction_id: Some(InteractionId::from("int_01J")),
            }],
            interactions: vec![interaction_open_payload()],
            active_turns: vec![ActiveTurnState {
                companion_id: CompanionId::from("ene"),
                turn_id: TurnId::from("turn_01J"),
                origin_utterance_id: Some(UtteranceId::from("utt_01J")),
                phase: TurnPhase::Speaking,
                buffered_text: "えっ、".to_owned(),
            }],
        }
    }

    fn interaction_open_payload() -> InteractionOpenPayload {
        InteractionOpenPayload {
            interaction_id: InteractionId::from("int_01J"),
            display: InteractionDisplay::Open,
            companion_id: CompanionId::from("ene"),
            scope: CallScope::WorkRun {
                session_id: WorkSessionId::from("ws_01J"),
                run_id: ene_domain::id::WorkRunId::from("run_01J"),
            },
            request: InteractionRequest {
                answerer: Answerer::User,
                title: LocalizedText::Plain("メールを送信".to_owned()),
                source_label: "Mail MCP".to_owned(),
                operation: "mail.send".to_owned(),
                subjects: vec!["client@example.com".to_owned()],
                arguments_json: "{}".to_owned(),
                risk: Risk::External,
                command: false,
                choices: vec![InteractionChoice {
                    id: "allow_once".to_owned(),
                    label: LocalizedText::Plain("今回だけ承認".to_owned()),
                    style: InteractionChoiceStyle::Primary,
                    detail: None,
                }],
                ttl_seconds: None,
            },
        }
    }

    #[test]
    fn interaction_open_flattens_the_domain_request() -> anyhow::Result<()> {
        let value = serde_json::to_value(interaction_open_payload())?;
        assert_eq!(
            value,
            json!({
                "interaction_id": "int_01J",
                "display": "open",
                "companion_id": "ene",
                "scope": {
                    "type": "work_run",
                    "session_id": "ws_01J",
                    "run_id": "run_01J"
                },
                "answerer": "user",
                "title": "メールを送信",
                "source_label": "Mail MCP",
                "operation": "mail.send",
                "subjects": ["client@example.com"],
                "arguments_json": "{}",
                "risk": "external",
                "command": false,
                "choices": [{
                    "id": "allow_once",
                    "label": "今回だけ承認",
                    "style": "primary",
                    "detail": null
                }],
                "ttl_seconds": null
            })
        );
        Ok(())
    }

    #[test]
    fn interaction_display_defaults_to_open_and_names_the_doc_kinds() -> anyhow::Result<()> {
        assert_eq!(InteractionDisplay::default(), InteractionDisplay::Open);
        assert_eq!(
            serde_json::to_value(InteractionDisplay::Open)?,
            json!("open")
        );
        assert_eq!(
            serde_json::to_value(InteractionDisplay::Badge)?,
            json!("badge")
        );
        // A payload without `display` still decodes, defaulting to `open`.
        let mut value = serde_json::to_value(interaction_open_payload())?;
        value
            .as_object_mut()
            .expect("payload is an object")
            .remove("display");
        let parsed: InteractionOpenPayload = serde_json::from_value(value)?;
        assert_eq!(parsed.display, InteractionDisplay::Open);
        Ok(())
    }

    #[test]
    fn server_state_frames_round_trip() -> anyhow::Result<()> {
        round_trip_server(
            &ServerControlMessage::Welcome(WelcomePayload {
                session_id: "sess_1".to_owned(),
                supported_versions: vec![1],
            }),
            "welcome",
        )?;
        round_trip_server(
            &ServerControlMessage::Error(ErrorPayload {
                reason: ErrorReason::UnsupportedVersion,
                message: "bad version".to_owned(),
                field: None,
                supported_versions: Some(vec![1]),
            }),
            "error",
        )?;
        round_trip_server(
            &ServerControlMessage::StateSnapshot(Box::new(snapshot_payload())),
            "state.snapshot",
        )?;
        round_trip_server(
            &ServerControlMessage::StateSettings(Box::new(StateSettingsPayload {
                connections: vec![ConnectionRecordView {
                    connection_id: ConnectionId::from("conn_1"),
                    display_name: "OpenRouter".to_owned(),
                    provider: PluginId::from("ene.openrouter"),
                    settings: BTreeMap::from([("key".to_owned(), json!(null))]),
                    revision: 2,
                }],
                model_assignments: vec![ModelAssignmentEntry {
                    slot: "default".to_owned(),
                    connection_id: ConnectionId::from("conn_1"),
                    model: "some-model".to_owned(),
                    settings: BTreeMap::from([("context_length".to_owned(), json!(32768))]),
                    revision: 1,
                }],
                plugins: vec![PluginSettingsView {
                    plugin_id: PluginId::from("ene.approval"),
                    enabled: true,
                    settings: BTreeMap::new(),
                    revision: 4,
                }],
                last_checks: vec![ConnectionCheckView {
                    connection_id: ConnectionId::from("conn_1"),
                    ok: true,
                    detail: None,
                    checked_at: "2026-01-01T00:00:00Z".to_owned(),
                }],
                presets: vec![ModelPresetView {
                    preset_id: "cheap".to_owned(),
                    label: LocalizedText::Plain("Cheap".to_owned()),
                    assignments: Vec::new(),
                    revision: 1,
                }],
            })),
            "state.settings",
        )?;
        round_trip_server(
            &ServerControlMessage::StateCompanions {
                companions: snapshot_payload().companions,
            },
            "state.companions",
        )?;
        round_trip_server(
            &ServerControlMessage::StatePresences {
                presences: snapshot_payload().presences,
                voice_floor_client_id: Some(ClientId::from("desk-main-01")),
            },
            "state.presences",
        )?;
        round_trip_server(
            &ServerControlMessage::StateNodes {
                nodes: snapshot_payload().nodes,
            },
            "state.nodes",
        )?;
        round_trip_server(
            &ServerControlMessage::StateWorkSessions {
                work_sessions: snapshot_payload().work_sessions,
            },
            "state.work_sessions",
        )?;
        round_trip_server(
            &ServerControlMessage::StateGuard {
                interaction_pending: true,
            },
            "state.guard",
        )?;
        round_trip_server(&ServerControlMessage::Reply(ReplyPayload::ok()), "reply")?;
        round_trip_server(
            &ServerControlMessage::Reply(ReplyPayload::err(ErrorPayload {
                reason: ErrorReason::ChangedElsewhere,
                message: "changed elsewhere".to_owned(),
                field: None,
                supported_versions: None,
            })),
            "reply",
        )?;
        Ok(())
    }

    #[test]
    fn server_stream_frames_round_trip() -> anyhow::Result<()> {
        let delta = TurnDeltaPayload {
            companion_id: CompanionId::from("ene"),
            turn_id: TurnId::from("turn_01J"),
            origin_utterance_id: Some(UtteranceId::from("utt_01J")),
            text: "えっ、本当！？".to_owned(),
            cleared: false,
        };
        round_trip_server(
            &ServerControlMessage::TurnState(TurnStatePayload {
                companion_id: CompanionId::from("ene"),
                turn_id: TurnId::from("turn_01J"),
                origin_utterance_id: Some(UtteranceId::from("utt_01J")),
                origin_client_id: Some(ClientId::from("desk-main-01")),
                phase: TurnPhase::Thinking,
                failure: None,
            }),
            "turn.state",
        )?;
        round_trip_server(&ServerControlMessage::TurnDelta(delta), "turn.delta")?;
        round_trip_server(
            &ServerControlMessage::TurnExpression(TurnExpressionPayload {
                companion_id: CompanionId::from("ene"),
                turn_id: TurnId::from("turn_01J"),
                origin_utterance_id: None,
                expressions: vec![Expression {
                    kind: ene_domain::expression::ExpressionKind::Expr,
                    name: "surprised".to_owned(),
                    params: BTreeMap::new(),
                }],
            }),
            "turn.expression",
        )?;
        round_trip_server(
            &ServerControlMessage::ChatMessage(ChatMessagePayload {
                id: MessageId::from("msg_01J"),
                seq: 42,
                speaker_kind: SpeakerKind::Companion,
                companion_id: Some(CompanionId::from("ene")),
                speaker_name: Some("エネ".to_owned()),
                turn_id: Some(TurnId::from("turn_01J")),
                cause: Some(MessageCause {
                    kind: StimulusKind::ScheduleDue,
                    label: "予定：水やり".to_owned(),
                }),
                origin_utterance_id: Some(UtteranceId::from("utt_01J")),
                origin_client_id: Some(ClientId::from("desk-main-01")),
                witness_companion_ids: vec![CompanionId::from("ene")],
                input: None,
                text: "hello".to_owned(),
                attachments: vec![Attachment {
                    name: "note.txt".to_owned(),
                    content: "body".to_owned(),
                }],
                interrupted: false,
                created_at: "2026-01-01T00:00:00Z".to_owned(),
            }),
            "chat.message",
        )?;
        round_trip_server(
            &ServerControlMessage::InteractionOpen(interaction_open_payload()),
            "interaction.open",
        )?;
        round_trip_server(
            &ServerControlMessage::InteractionClosed {
                interaction_id: InteractionId::from("int_01J"),
                reason: InteractionCloseReason::Answered,
            },
            "interaction.closed",
        )?;
        round_trip_server(
            &ServerControlMessage::NodeInvoke(NodeInvokePayload {
                call_id: CallId::from("call_01J"),
                companion_id: CompanionId::from("ene"),
                name: "workspace.edit".to_owned(),
                arguments: json!({ "path": "a.txt" }),
                readable_blob_ids: Vec::new(),
                timeout_ms: Some(180_000),
            }),
            "node.invoke",
        )?;
        round_trip_server(
            &ServerControlMessage::NodeCancel {
                call_id: CallId::from("call_01J"),
            },
            "node.cancel",
        )?;
        round_trip_server(
            &ServerControlMessage::WatchSet {
                rules: vec![WatchRule {
                    watch_id: WatchId::from("w_01J"),
                    kind: "window.focus".to_owned(),
                    filter: Some(WatchFilter {
                        match_key: "app_id".to_owned(),
                        pattern: "code".to_owned(),
                    }),
                }],
            },
            "watch.set",
        )?;
        round_trip_server(
            &ServerControlMessage::HistoryErased { companion_id: None },
            "history.erased",
        )?;
        round_trip_server(&ServerControlMessage::Ping, "ping")?;
        round_trip_server(&ServerControlMessage::Pong, "pong")?;
        Ok(())
    }

    #[test]
    fn reply_matches_the_doc_shape() -> anyhow::Result<()> {
        let accepted = ServerControlMessage::Reply(ReplyPayload::ok());
        let envelope = accepted.to_envelope(Some("client_msg_01J".to_owned()))?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "reply",
                "id": "client_msg_01J",
                "payload": { "ok": true }
            })
        );

        let refused = ServerControlMessage::Reply(ReplyPayload::err(ErrorPayload {
            reason: ErrorReason::ChangedElsewhere,
            message: "...".to_owned(),
            field: None,
            supported_versions: None,
        }));
        let envelope = refused.to_envelope(Some("client_msg_01J".to_owned()))?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "reply",
                "id": "client_msg_01J",
                "payload": {
                    "ok": false,
                    "error": { "reason": "changed_elsewhere", "message": "..." }
                }
            })
        );

        // Both shapes decode back through the envelope helper.
        let decoded = ServerControlMessage::from_envelope(envelope)?;
        assert_eq!(decoded, refused);
        Ok(())
    }

    #[test]
    fn turn_phase_names_the_doc_kinds() -> anyhow::Result<()> {
        for (phase, name) in [
            (TurnPhase::Thinking, "thinking"),
            (TurnPhase::Speaking, "speaking"),
            (TurnPhase::Completed, "completed"),
            (TurnPhase::Stopped, "stopped"),
            (TurnPhase::Failed, "failed"),
        ] {
            assert_eq!(serde_json::to_value(phase)?, json!(name));
            let parsed: TurnPhase = serde_json::from_value(json!(name))?;
            assert_eq!(parsed, phase);
        }
        Ok(())
    }

    #[test]
    fn chat_message_matches_the_doc_shape() -> anyhow::Result<()> {
        // A user message: `input` is set, `cause` is absent and skipped.
        let user_message = ChatMessagePayload {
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
            input: Some(MessageInput::Voice),
            text: "hello".to_owned(),
            attachments: Vec::new(),
            interrupted: false,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        let envelope = ServerControlMessage::ChatMessage(user_message.clone()).to_envelope(None)?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "chat.message",
                "payload": {
                    "id": "msg_01J",
                    "seq": 42,
                    "speaker_kind": "user",
                    "turn_id": "turn_01J",
                    "origin_utterance_id": "utt_01J",
                    "origin_client_id": "desk-main-01",
                    "witness_companion_ids": ["ene"],
                    "input": "voice",
                    "text": "hello",
                    "attachments": [],
                    "interrupted": false,
                    "created_at": "2026-01-01T00:00:00Z"
                }
            })
        );

        // A companion message with a non-user cause and an interruption.
        let companion_message = ChatMessagePayload {
            speaker_kind: SpeakerKind::Companion,
            companion_id: Some(CompanionId::from("ene")),
            speaker_name: Some("エネ".to_owned()),
            cause: Some(MessageCause {
                kind: StimulusKind::ScheduleDue,
                label: "予定：水やり".to_owned(),
            }),
            input: None,
            interrupted: true,
            ..user_message
        };
        let value = serde_json::to_value(companion_message)?;
        assert_eq!(
            value["cause"],
            json!({ "kind": "schedule.due", "label": "予定：水やり" })
        );
        assert_eq!(value["interrupted"], json!(true));
        assert!(value.get("input").is_none());
        // The extended shape still decodes, defaults included.
        let parsed: ChatMessagePayload = serde_json::from_value(value)?;
        assert_eq!(parsed.cause.expect("cause").kind, StimulusKind::ScheduleDue);
        assert!(parsed.interrupted);
        Ok(())
    }

    #[test]
    fn watch_set_matches_the_doc_shape() -> anyhow::Result<()> {
        let message = ServerControlMessage::WatchSet {
            rules: vec![WatchRule {
                watch_id: WatchId::from("w_01J"),
                kind: "window.focus".to_owned(),
                filter: Some(WatchFilter {
                    match_key: "app_id".to_owned(),
                    pattern: "code".to_owned(),
                }),
            }],
        };
        let envelope = message.to_envelope(None)?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "watch.set",
                "payload": {
                    "rules": [{
                        "watch_id": "w_01J",
                        "kind": "window.focus",
                        "filter": { "match": "app_id", "pattern": "code" }
                    }]
                }
            })
        );
        Ok(())
    }

    #[test]
    fn unsupported_versions_and_unknown_kinds_are_rejected() -> anyhow::Result<()> {
        let bad_version = RawEnvelope {
            v: 2,
            kind: "ping".to_owned(),
            id: None,
            payload: serde_json::Value::Null,
        };
        let error = ClientControlMessage::from_envelope(bad_version).unwrap_err();
        assert_eq!(
            error.downcast_ref::<EnvelopeError>(),
            Some(&EnvelopeError::UnsupportedVersion {
                found: 2,
                supported: &[1],
            })
        );

        let unknown = RawEnvelope {
            v: 1,
            kind: "nope".to_owned(),
            id: None,
            payload: serde_json::Value::Null,
        };
        assert!(ServerControlMessage::from_envelope(unknown).is_err());
        Ok(())
    }
}
