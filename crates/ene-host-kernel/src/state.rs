//! The pure core state machine: clients, exclusive companion residency, active
//! turns and the frames every connection is told about.
//!
//! Every method here is synchronous and does no IO, so the whole attention
//! layer is testable in milliseconds. A transition sends its own frames while
//! the state lock is held, so the order a connection sees always equals the
//! order the state went through. A connection that joins gets a snapshot, never
//! the frames from before it.

use crate::clock::now_millis;
use crate::error::{KernelError, KernelResult};
use ene_domain::{
    expression::Expression,
    id::{ClientId, CompanionId, TurnId, UtteranceId},
    safety::{Attachment, Stimulus, StimulusKind},
    types::{BodyCatalog, ClientRole, ToolDef},
};
use ene_protocol::control::{
    ActiveTurnState, ChatMessagePayload, MessageInput, PresenceState, ServerControlMessage,
    TurnDeltaPayload, TurnExpressionPayload, TurnFailure, TurnPhase, TurnStatePayload,
    TurnStreamPhase,
};
use ene_store::timeline::StoredMessage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use tokio::sync::broadcast;

/// How many frames a connection may fall behind before it is asked to
/// reconnect.
pub const FRAME_CAPACITY: usize = 512;
/// How many client messages are kept for a resend, so a host that runs for weeks
/// never grows its memory with the messages it has already answered.
pub const MAX_REMEMBERED_UTTERANCES: usize = 1_024;

/// One frame the kernel sends, and the one connection that may see it.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// The connection it is for; `None` means every connection.
    pub to: Option<ClientId>,
    pub message: ServerControlMessage,
}

/// What one connected client declares about its `presence` role.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PresenceDeclaration {
    pub audio_input: bool,
    pub audio_output: bool,
    pub interruptible: bool,
    pub approval_ui: bool,
    pub body: BodyCatalog,
    pub watch_kinds: Vec<String>,
}

impl Default for PresenceDeclaration {
    fn default() -> Self {
        Self {
            audio_input: false,
            audio_output: false,
            interruptible: true,
            approval_ui: false,
            body: BodyCatalog::default(),
            watch_kinds: Vec::new(),
        }
    }
}

/// What one connected client declares about its `node` role.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeDeclaration {
    pub label: String,
    pub enabled: bool,
    pub summary: String,
    pub tools: Vec<ToolDef>,
    pub watch_kinds: Vec<String>,
}

impl Default for NodeDeclaration {
    fn default() -> Self {
        Self {
            label: String::new(),
            enabled: true,
            summary: String::new(),
            tools: Vec::new(),
            watch_kinds: Vec::new(),
        }
    }
}

/// One `hello` / `client.update` declaration.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientHello {
    pub client_id: ClientId,
    pub label: String,
    pub roles: Vec<ClientRole>,
    pub presence: Option<PresenceDeclaration>,
    pub node: Option<NodeDeclaration>,
}

/// A client holding the `presence` role.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectedPresence {
    pub client_id: ClientId,
    pub label: String,
    pub audio_input: bool,
    pub audio_output: bool,
    pub interruptible: bool,
    pub approval_ui: bool,
    pub body: BodyCatalog,
    pub watch_kinds: Vec<String>,
}

/// A client holding the `node` role.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectedNode {
    pub client_id: ClientId,
    pub label: String,
    pub enabled: bool,
    pub summary: String,
    pub tools: Vec<ToolDef>,
    pub watch_kinds: Vec<String>,
}

/// Where one companion currently lives, and how many times it has moved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionResidency {
    pub presence_client_id: Option<ClientId>,
    pub presence_epoch: u64,
    pub dismissed: bool,
}

/// One turn in flight: what the snapshot draws, plus the device the person
/// spoke from, which only `turn.state` carries.
#[derive(Clone, Debug, PartialEq)]
pub struct RunningTurn {
    pub state: ActiveTurnState,
    pub origin_client_id: Option<ClientId>,
}

/// The pure core state: who is connected, where each companion lives, and which
/// turns are in flight.
#[derive(Debug)]
pub struct CoreState {
    presences: BTreeMap<ClientId, ConnectedPresence>,
    nodes: BTreeMap<ClientId, ConnectedNode>,
    residency: BTreeMap<CompanionId, CompanionResidency>,
    voice_floor_client_id: Option<ClientId>,
    active_turns: BTreeMap<TurnId, RunningTurn>,
    /// The client message each utterance id answers, oldest first, so a resend
    /// is recognised while the binding stays bounded.
    utterances: VecDeque<(String, UtteranceId)>,
    /// Moves on whenever messages disappear, so a client that missed one knows
    /// to read its history again.
    history_epoch: u64,
    frames: broadcast::Sender<Frame>,
}

impl CoreState {
    /// An empty state, sending its frames on `frames`. The epoch starts from
    /// the clock, so a restart moves it on without a migration.
    pub fn new(frames: broadcast::Sender<Frame>) -> Self {
        Self {
            presences: BTreeMap::new(),
            nodes: BTreeMap::new(),
            residency: BTreeMap::new(),
            voice_floor_client_id: None,
            active_turns: BTreeMap::new(),
            utterances: VecDeque::new(),
            history_epoch: now_millis(),
            frames,
        }
    }

    /// The epoch of the history: it moves on whenever messages disappear.
    pub fn history_epoch(&self) -> u64 {
        self.history_epoch
    }

    /// A receiver for the frames from now on.
    pub fn frames(&self) -> broadcast::Receiver<Frame> {
        self.frames.subscribe()
    }

    /// Sends one frame to the connection it is for.
    fn send(&self, to: Option<ClientId>, message: ServerControlMessage) {
        if self.frames.send(Frame { to, message }).is_err() {
            tracing::debug!("no connection is listening for kernel frames");
        }
    }

    /// Sends one frame to every connection.
    pub fn announce(&self, message: ServerControlMessage) {
        self.send(None, message);
    }

    /// Every connected presence with the companions it currently holds.
    pub fn presence_states(&self) -> Vec<PresenceState> {
        self.presences
            .values()
            .map(|presence| PresenceState {
                client_id: presence.client_id.clone(),
                label: presence.label.clone(),
                roles: self.roles_of(&presence.client_id),
                active_companion_ids: self.companions_on(&presence.client_id),
                connected: true,
            })
            .collect()
    }

    /// Tells every connection where the companions and the voice floor are.
    pub fn send_presences(&self) {
        self.send(
            None,
            ServerControlMessage::StatePresences {
                presences: self.presence_states(),
                voice_floor_client_id: self.voice_floor_client_id.clone(),
            },
        );
    }

    /// Registers what a client declares. A reconnect never takes a companion
    /// away from the presence the person last called it to.
    pub fn connect_client(&mut self, hello: &ClientHello) {
        self.store_presence(hello);
        self.store_node(hello);
        if hello.presence.is_some() {
            self.refresh_voice_floor();
        }
        self.send_presences();
    }

    /// Replaces what a connected client declares. The companion stays where it
    /// is: only `companion.call` moves it.
    pub fn update_client(&mut self, hello: &ClientHello) {
        self.store_presence(hello);
        self.store_node(hello);
        if hello
            .presence
            .as_ref()
            .is_none_or(|body| !body.audio_output)
        {
            self.refresh_voice_floor();
        }
        self.send_presences();
    }

    /// Forgets a client. The companions that were on it keep their timeline and
    /// become placeable again, without being dismissed.
    pub fn disconnect_client(&mut self, client_id: &ClientId) {
        self.presences.remove(client_id);
        self.nodes.remove(client_id);
        self.refresh_voice_floor();
        self.send_presences();
    }

    /// Gives one companion that no presence holds to this presence, answering
    /// whether it moved.
    pub fn place_companion_if_unheld(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> bool {
        if !self.presences.contains_key(client_id) {
            return false;
        }
        let Some(residency) = self.residency.get_mut(companion_id) else {
            return false;
        };
        if residency.presence_client_id.is_some() || residency.dismissed {
            return false;
        }
        residency.presence_client_id = Some(client_id.clone());
        residency.presence_epoch = residency.presence_epoch.saturating_add(1);
        self.send_presences();
        true
    }

    /// Frees one companion from a presence that went away, answering whether it
    /// was still there.
    pub fn vacate_companion(&mut self, client_id: &ClientId, companion_id: &CompanionId) -> bool {
        let Some(residency) = self.residency.get_mut(companion_id) else {
            return false;
        };
        if residency.presence_client_id.as_ref() != Some(client_id) {
            return false;
        }
        residency.presence_client_id = None;
        self.send_presences();
        true
    }

    /// Moves a companion to the presence the person just called it to, and
    /// answers the new presence generation.
    ///
    /// A reply already in flight is never cut short: the turn continues on the
    /// new presence, which is told to clear its display and draw the part
    /// already produced.
    pub fn call_companion(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        if !self.presences.contains_key(client_id) {
            return Err(KernelError::forbidden(format!(
                "{client_id} holds no presence role"
            )));
        }
        let residency = self.residency.entry(companion_id.clone()).or_default();
        residency.presence_client_id = Some(client_id.clone());
        residency.dismissed = false;
        residency.presence_epoch = residency.presence_epoch.saturating_add(1);
        let epoch = residency.presence_epoch;
        self.send_presences();
        self.draw_running_turn(client_id, companion_id);
        Ok(epoch)
    }

    /// Draws on the presence that just received a companion what its running
    /// turn had already shown: the display is cleared first, then the text so
    /// far, so the new device ends up with exactly the reply being written.
    fn draw_running_turn(&self, client_id: &ClientId, companion_id: &CompanionId) {
        let Some(turn) = self
            .active_turns
            .values()
            .find(|turn| &turn.state.companion_id == companion_id)
        else {
            return;
        };
        let turn_id = turn.state.turn_id.clone();
        let origin_utterance_id = turn.state.origin_utterance_id.clone();
        let buffered_text = turn.state.buffered_text.clone();
        self.send(
            Some(client_id.clone()),
            ServerControlMessage::TurnDelta(TurnDeltaPayload {
                companion_id: companion_id.clone(),
                turn_id: turn_id.clone(),
                origin_utterance_id: origin_utterance_id.clone(),
                phase: TurnStreamPhase::Main,
                text: String::new(),
                cleared: true,
            }),
        );
        if buffered_text.is_empty() {
            return;
        }
        self.send(
            Some(client_id.clone()),
            ServerControlMessage::TurnDelta(TurnDeltaPayload {
                companion_id: companion_id.clone(),
                turn_id,
                origin_utterance_id,
                phase: TurnStreamPhase::Main,
                text: buffered_text,
                cleared: false,
            }),
        );
    }

    /// Puts a companion to rest: it appears on no presence until called again.
    pub fn dismiss_companion(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        let residency = self.residency.entry(companion_id.clone()).or_default();
        if residency.presence_client_id.as_ref() != Some(client_id) {
            return Err(KernelError::conflict(format!(
                "{companion_id} is not on {client_id}"
            )));
        }
        residency.presence_client_id = None;
        residency.dismissed = true;
        residency.presence_epoch = residency.presence_epoch.saturating_add(1);
        let epoch = residency.presence_epoch;
        self.send_presences();
        Ok(epoch)
    }

    /// Sets where a companion lives without sending anything, for loading the
    /// stored state at startup.
    pub fn set_residency(
        &mut self,
        companion_id: CompanionId,
        presence_client_id: Option<ClientId>,
        presence_epoch: u64,
        dismissed: bool,
    ) {
        self.residency.insert(
            companion_id,
            CompanionResidency {
                presence_client_id,
                presence_epoch,
                dismissed,
            },
        );
    }

    /// Where one companion lives now.
    pub fn residency_of(&self, companion_id: &CompanionId) -> Option<&CompanionResidency> {
        self.residency.get(companion_id)
    }

    /// The companions currently shown on one presence, in id order.
    pub fn companions_on(&self, client_id: &ClientId) -> Vec<CompanionId> {
        self.residency
            .iter()
            .filter(|(_, residency)| residency.presence_client_id.as_ref() == Some(client_id))
            .map(|(companion_id, _)| companion_id.clone())
            .collect()
    }

    /// The presence one companion is on now.
    pub fn presence_of(&self, companion_id: &CompanionId) -> Option<&ConnectedPresence> {
        let client_id = self
            .residency_of(companion_id)?
            .presence_client_id
            .as_ref()?;
        self.presences.get(client_id)
    }

    /// One connected presence.
    pub fn presence(&self, client_id: &ClientId) -> Option<&ConnectedPresence> {
        self.presences.get(client_id)
    }

    /// One connected node.
    pub fn node(&self, client_id: &ClientId) -> Option<&ConnectedNode> {
        self.nodes.get(client_id)
    }

    /// Every connected presence, in client id order.
    pub fn presences(&self) -> impl Iterator<Item = &ConnectedPresence> {
        self.presences.values()
    }

    /// Every connected node, in client id order.
    pub fn nodes(&self) -> impl Iterator<Item = &ConnectedNode> {
        self.nodes.values()
    }

    /// Which roles one client holds right now.
    pub fn roles_of(&self, client_id: &ClientId) -> Vec<ClientRole> {
        let mut roles = Vec::new();
        if self.presences.contains_key(client_id) {
            roles.push(ClientRole::Presence);
        }
        if self.nodes.contains_key(client_id) {
            roles.push(ClientRole::Node);
        }
        roles
    }

    /// The presence whose voice output currently has the floor.
    pub fn voice_floor_client_id(&self) -> Option<&ClientId> {
        self.voice_floor_client_id.as_ref()
    }

    /// Forgets a companion that was deleted, and tells every connection that
    /// its history is gone.
    pub fn delete_companion(&mut self, companion_id: &CompanionId) {
        self.residency.remove(companion_id);
        self.history_erased(Some(companion_id));
        self.send_presences();
    }

    /// Moves the history epoch on and tells every connection what was erased.
    pub fn history_erased(&mut self, companion_id: Option<&CompanionId>) {
        self.history_epoch = self.history_epoch.saturating_add(1);
        self.send(
            None,
            ServerControlMessage::HistoryErased {
                companion_id: companion_id.cloned(),
            },
        );
    }

    /// Moves the history epoch on for a retraction; the failed turn already
    /// carries the text it took back.
    pub fn message_retracted(&mut self) {
        self.history_epoch = self.history_epoch.saturating_add(1);
    }

    /// Tells every connection about one confirmed message.
    pub fn message_saved(&self, message: &StoredMessage) {
        self.send(
            None,
            ServerControlMessage::ChatMessage(chat_payload(message)),
        );
    }

    /// Enforces the sender rules of `docs/api.md` 3-4: a paired client may only
    /// emit the kinds it actually speaks for, and no stimulus may ask for more
    /// urgency than its kind allows.
    pub fn validate_client_stimulus(
        &self,
        client_id: &ClientId,
        roles: &[ClientRole],
        stimulus: &Stimulus,
    ) -> KernelResult<()> {
        let roles = if roles.is_empty() {
            self.roles_of(client_id)
        } else {
            roles.to_vec()
        };
        if roles.is_empty() {
            return Err(KernelError::unauthorized(format!(
                "{client_id} is not connected"
            )));
        }
        let presence = roles.contains(&ClientRole::Presence);
        let node = roles.contains(&ClientRole::Node);
        if !stimulus.kind.client_emittable() {
            return Err(KernelError::forbidden(format!(
                "{client_id} may not send {:?}: only the host emits it",
                stimulus.kind
            )));
        }
        match stimulus.kind {
            StimulusKind::UserText
            | StimulusKind::PresenceTouch
            | StimulusKind::PresenceObservation
                if !presence =>
            {
                return Err(KernelError::forbidden(format!(
                    "{client_id} holds no presence role, so it may not send {:?}",
                    stimulus.kind
                )));
            }
            StimulusKind::NodeEvent if !node => {
                return Err(KernelError::forbidden(format!(
                    "{client_id} holds no node role, so it may not send a node event"
                )));
            }
            _ => {}
        }
        if stimulus.urgency.rank() > stimulus.kind.max_urgency().rank() {
            return Err(KernelError::invalid(
                "urgency",
                format!(
                    "{:?} may not be more urgent than {:?}",
                    stimulus.kind,
                    stimulus.kind.max_urgency()
                ),
            ));
        }
        Ok(())
    }

    /// Records which turn answers one client message, so a resend is accepted
    /// once and the same utterance id comes back. The oldest binding is dropped
    /// once the queue is full: a resend that arrives after a thousand further
    /// messages is a new utterance anyway.
    pub fn remember_utterance(&mut self, client_msg_id: &str, utterance_id: &UtteranceId) {
        if self.utterances.len() == MAX_REMEMBERED_UTTERANCES {
            self.utterances.pop_front();
        }
        self.utterances
            .push_back((client_msg_id.to_owned(), utterance_id.clone()));
    }

    /// The utterance one client message already started.
    pub fn utterance(&self, client_msg_id: &str) -> Option<&UtteranceId> {
        self.utterances
            .iter()
            .find_map(|(id, utterance_id)| (id == client_msg_id).then_some(utterance_id))
    }

    /// Registers a turn that is starting, and tells every connection it began.
    pub fn begin_turn(&mut self, turn: RunningTurn) {
        let message = ServerControlMessage::TurnState(turn_state(&turn, None));
        self.active_turns.insert(turn.state.turn_id.clone(), turn);
        self.send(None, message);
    }

    /// Moves a running turn to its next phase.
    pub fn set_turn_phase(&mut self, turn_id: &TurnId, phase: TurnPhase) {
        let Some(turn) = self.active_turns.get_mut(turn_id) else {
            return;
        };
        turn.state.phase = phase;
        let message = ServerControlMessage::TurnState(turn_state(turn, None));
        self.send(None, message);
    }

    /// Appends what a turn just wrote and sends it to the presence its companion
    /// is on, if any.
    pub fn turn_text(&mut self, turn_id: &TurnId, phase: TurnStreamPhase, text: &str) {
        let Some(turn) = self.active_turns.get_mut(turn_id) else {
            return;
        };
        turn.state.buffered_text.push_str(text);
        let message = TurnDeltaPayload {
            companion_id: turn.state.companion_id.clone(),
            turn_id: turn_id.clone(),
            origin_utterance_id: turn.state.origin_utterance_id.clone(),
            phase,
            text: text.to_owned(),
            cleared: false,
        };
        self.send(self.holder(&message.companion_id), {
            ServerControlMessage::TurnDelta(message)
        });
    }

    /// Sends the expressions a turn just played to the presence its companion
    /// is on, if any.
    pub fn turn_expressions(&mut self, turn_id: &TurnId, expressions: Vec<Expression>) {
        let Some(turn) = self.active_turns.get(turn_id) else {
            return;
        };
        let message = TurnExpressionPayload {
            companion_id: turn.state.companion_id.clone(),
            turn_id: turn_id.clone(),
            origin_utterance_id: turn.state.origin_utterance_id.clone(),
            expressions,
        };
        self.send(self.holder(&message.companion_id), {
            ServerControlMessage::TurnExpression(message)
        });
    }

    /// Ends a running turn and sends its last state in the same transition.
    pub fn end_turn(&mut self, turn_id: &TurnId, phase: TurnPhase, failure: Option<TurnFailure>) {
        let Some(mut turn) = self.active_turns.remove(turn_id) else {
            return;
        };
        turn.state.phase = phase;
        self.send(
            None,
            ServerControlMessage::TurnState(turn_state(&turn, failure)),
        );
    }

    /// The turn one companion is answering right now.
    pub fn active_turn_for(&self, companion_id: &CompanionId) -> Option<&ActiveTurnState> {
        self.active_turns
            .values()
            .find(|turn| &turn.state.companion_id == companion_id)
            .map(|turn| &turn.state)
    }

    /// Every turn in flight, in turn id order.
    pub fn active_turns(&self) -> Vec<ActiveTurnState> {
        self.active_turns
            .values()
            .map(|turn| turn.state.clone())
            .collect()
    }

    /// The presence one companion is drawn on right now.
    fn holder(&self, companion_id: &CompanionId) -> Option<ClientId> {
        self.residency.get(companion_id)?.presence_client_id.clone()
    }

    fn store_presence(&mut self, hello: &ClientHello) {
        let Some(declaration) = &hello.presence else {
            self.presences.remove(&hello.client_id);
            return;
        };
        self.presences.insert(
            hello.client_id.clone(),
            ConnectedPresence {
                client_id: hello.client_id.clone(),
                label: hello.label.clone(),
                audio_input: declaration.audio_input,
                audio_output: declaration.audio_output,
                interruptible: declaration.interruptible,
                approval_ui: declaration.approval_ui,
                body: declaration.body.clone(),
                watch_kinds: declaration.watch_kinds.clone(),
            },
        );
    }

    fn store_node(&mut self, hello: &ClientHello) {
        let Some(declaration) = &hello.node else {
            self.nodes.remove(&hello.client_id);
            return;
        };
        self.nodes.insert(
            hello.client_id.clone(),
            ConnectedNode {
                client_id: hello.client_id.clone(),
                label: declaration.label.clone(),
                enabled: declaration.enabled,
                summary: declaration.summary.clone(),
                tools: declaration.tools.clone(),
                watch_kinds: declaration.watch_kinds.clone(),
            },
        );
    }

    fn refresh_voice_floor(&mut self) {
        let current_is_audible = self
            .voice_floor_client_id
            .as_ref()
            .and_then(|client_id| self.presences.get(client_id))
            .is_some_and(|presence| presence.audio_output);
        if current_is_audible {
            return;
        }
        self.voice_floor_client_id = self
            .presences
            .values()
            .find(|presence| presence.audio_output)
            .map(|presence| presence.client_id.clone());
    }
}

/// The `turn.state` frame one running turn is shown as. The utterance and the
/// device are carried only when the turn answers the person's own words.
fn turn_state(turn: &RunningTurn, failure: Option<TurnFailure>) -> TurnStatePayload {
    TurnStatePayload {
        companion_id: turn.state.companion_id.clone(),
        turn_id: turn.state.turn_id.clone(),
        origin_utterance_id: turn.state.origin_utterance_id.clone(),
        origin_client_id: turn.origin_client_id.clone(),
        phase: turn.state.phase,
        failure,
    }
}

/// One message as both the live stream and `/v1/history` name it.
pub fn chat_payload(message: &StoredMessage) -> ChatMessagePayload {
    ChatMessagePayload {
        id: message.id.clone(),
        seq: u64::try_from(message.seq).unwrap_or_default(),
        speaker_kind: message.speaker_kind,
        companion_id: message.companion_id.clone(),
        speaker_name: Some(message.speaker_name.clone()).filter(|name| !name.is_empty()),
        turn_id: message.turn_id.clone(),
        // The stored message keeps the full cause in its turn record; the
        // heading it shows above the text is not one of the columns here.
        cause: None,
        origin_utterance_id: message.origin_utterance_id.clone(),
        origin_client_id: message.origin_client_id.clone(),
        witness_companion_ids: message.witness_companion_ids.clone(),
        input: message.input.as_deref().and_then(message_input),
        text: message.text.clone(),
        attachments: attachments_of(&message.attachments_json),
        interrupted: message.interrupted,
        created_at: message.created_at.clone(),
    }
}

/// How the person's message reached the host, when the column says it.
fn message_input(input: &str) -> Option<MessageInput> {
    match input {
        "typed" => Some(MessageInput::Typed),
        "voice" => Some(MessageInput::Voice),
        _ => None,
    }
}

/// The attachments one stored row carries, or none when the column is not a
/// list this host understands.
fn attachments_of(attachments_json: &str) -> Vec<Attachment> {
    serde_json::from_str(attachments_json).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::types::Urgency;

    /// A state and the frames it sends.
    fn state() -> (CoreState, broadcast::Receiver<Frame>) {
        let (frames, receiver) = broadcast::channel(64);
        (CoreState::new(frames), receiver)
    }

    fn hello(client_id: &str) -> ClientHello {
        ClientHello {
            client_id: ClientId::from(client_id),
            label: client_id.to_owned(),
            roles: vec![ClientRole::Presence],
            presence: Some(PresenceDeclaration::default()),
            node: None,
        }
    }

    fn stimulus(kind: StimulusKind, urgency: Urgency) -> Stimulus {
        Stimulus {
            id: "m1".to_owned(),
            kind,
            urgency,
            source_client_id: None,
            target_companion_id: None,
            text: Some("hello".to_owned()),
            attachments: Vec::new(),
            watch_ids: Vec::new(),
            blob_ids: Vec::new(),
            local_only: false,
            metadata: BTreeMap::new(),
        }
    }

    fn holds(state: &CoreState, companion_id: &str) -> (Option<ClientId>, bool) {
        let residency = state
            .residency_of(&CompanionId::from(companion_id))
            .expect("the companion is known");
        (residency.presence_client_id.clone(), residency.dismissed)
    }

    /// Every frame waiting on the channel, in the order they were sent.
    fn drained(receiver: &mut broadcast::Receiver<Frame>) -> Vec<Frame> {
        let mut frames = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            frames.push(frame);
        }
        frames
    }

    #[test]
    fn a_called_companion_moves_and_never_splits() {
        let (mut state, mut frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.connect_client(&hello("desk"));
        state.connect_client(&hello("phone"));
        drained(&mut frames);

        assert_eq!(state.companions_on(&ClientId::from("phone")), Vec::new());
        let epoch = state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("presence may call");
        assert_eq!(epoch, 2);
        assert_eq!(state.companions_on(&ClientId::from("desk")), Vec::new());
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );

        let sent = drained(&mut frames);
        assert!(
            sent.iter().any(|frame| matches!(
                &frame.message,
                ServerControlMessage::StatePresences { presences, .. }
                    if presences.iter().any(|presence| presence.client_id == ClientId::from("phone")
                        && presence.active_companion_ids == vec![CompanionId::from("ene")])
            )),
            "the move is told to every connection: {sent:#?}"
        );
    }

    #[test]
    fn reconnecting_never_steals_a_companion() {
        let (mut state, _frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("phone")),
            4,
            false,
        );
        state.connect_client(&hello("desk"));
        assert!(
            !state.place_companion_if_unheld(&ClientId::from("desk"), &CompanionId::from("ene"))
        );

        assert_eq!(state.companions_on(&ClientId::from("desk")), Vec::new());
        assert_eq!(holds(&state, "ene"), (Some(ClientId::from("phone")), false));
    }

    #[test]
    fn an_unheld_companion_lands_on_the_next_presence() {
        let (mut state, _frames) = state();
        state.set_residency(CompanionId::from("ene"), None, 2, false);
        state.set_residency(
            CompanionId::from("shizuku"),
            Some(ClientId::from("phone")),
            3,
            false,
        );
        state.connect_client(&hello("desk"));
        assert!(
            state.place_companion_if_unheld(&ClientId::from("desk"), &CompanionId::from("ene"))
        );
        assert!(
            !state
                .place_companion_if_unheld(&ClientId::from("desk"), &CompanionId::from("shizuku"))
        );

        assert_eq!(
            state.companions_on(&ClientId::from("desk")),
            vec![CompanionId::from("ene")]
        );
        assert_eq!(
            state
                .residency_of(&CompanionId::from("ene"))
                .map(|r| r.presence_epoch),
            Some(3)
        );
    }

    #[test]
    fn a_node_only_client_holds_no_companion() {
        let (mut state, _frames) = state();
        state.set_residency(CompanionId::from("ene"), None, 0, false);
        let mut node = hello("raspi");
        node.presence = None;
        node.node = Some(NodeDeclaration::default());
        node.roles = vec![ClientRole::Node];
        state.connect_client(&node);
        assert!(
            !state.place_companion_if_unheld(&ClientId::from("raspi"), &CompanionId::from("ene"))
        );

        assert_eq!(state.presences().count(), 0);
        assert_eq!(
            state
                .residency_of(&CompanionId::from("ene"))
                .map(|r| r.presence_epoch),
            Some(0)
        );
    }

    #[test]
    fn dismissing_keeps_a_companion_off_every_presence_until_called() {
        let (mut state, _frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.connect_client(&hello("desk"));

        let epoch = state
            .dismiss_companion(&ClientId::from("desk"), &CompanionId::from("ene"))
            .expect("the holder may dismiss");
        assert_eq!(epoch, 2);
        assert_eq!(holds(&state, "ene"), (None, true));

        state.connect_client(&hello("phone"));
        assert_eq!(state.companions_on(&ClientId::from("phone")), Vec::new());

        state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("calling revives it");
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );
        assert!(
            !state
                .residency_of(&CompanionId::from("ene"))
                .expect("held")
                .dismissed
        );
    }

    #[test]
    fn a_dismissed_companion_cannot_be_dismissed_by_a_stranger() {
        let (mut state, _frames) = state();
        state.connect_client(&hello("desk"));
        state.connect_client(&hello("phone"));
        let error = state
            .dismiss_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect_err("nobody holds it");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::Conflict);
    }

    #[test]
    fn disconnecting_frees_the_companion_without_dismissing_it() {
        let (mut state, _frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            7,
            false,
        );
        state.connect_client(&hello("desk"));
        assert!(state.vacate_companion(&ClientId::from("desk"), &CompanionId::from("ene")));
        assert!(
            !state.vacate_companion(&ClientId::from("phone"), &CompanionId::from("ene")),
            "a companion is only freed by the presence it is on"
        );
        state.disconnect_client(&ClientId::from("desk"));

        let freed = state.residency_of(&CompanionId::from("ene")).expect("held");
        assert_eq!(freed.presence_client_id, None);
        assert!(!freed.dismissed);
        assert_eq!(freed.presence_epoch, 7, "only a handoff moves the epoch");
    }

    #[test]
    fn the_voice_floor_falls_to_another_audible_presence() {
        let (mut state, _frames) = state();
        let mut desk = hello("desk");
        desk.presence = Some(PresenceDeclaration {
            audio_output: true,
            ..PresenceDeclaration::default()
        });
        state.connect_client(&desk);
        assert_eq!(state.voice_floor_client_id(), Some(&ClientId::from("desk")));

        state.connect_client(&hello("phone"));
        assert_eq!(
            state.voice_floor_client_id(),
            Some(&ClientId::from("desk")),
            "a silent presence does not take the floor"
        );

        state.disconnect_client(&ClientId::from("desk"));
        assert_eq!(state.voice_floor_client_id(), None);
    }

    #[test]
    fn the_erasure_moves_the_history_epoch_and_names_what_went() {
        let (mut state, mut frames) = state();
        let start = state.history_epoch();
        assert!(start > 1_600_000_000_000, "the epoch starts from the clock");

        state.history_erased(Some(&CompanionId::from("ene")));
        assert_eq!(state.history_epoch(), start + 1);
        state.message_retracted();
        assert_eq!(state.history_epoch(), start + 2);

        let sent = drained(&mut frames);
        assert_eq!(sent.len(), 1, "a retraction only moves the epoch");
        assert!(matches!(
            &sent[0].message,
            ServerControlMessage::HistoryErased {
                companion_id: Some(companion_id)
            } if companion_id.as_str() == "ene"
        ));
    }

    #[test]
    fn stimulus_kinds_are_checked_against_the_sender_role() {
        let (mut state, _frames) = state();
        state.connect_client(&hello("desk"));
        let presence = ClientId::from("desk");
        assert!(
            state
                .validate_client_stimulus(
                    &presence,
                    &[],
                    &stimulus(StimulusKind::UserText, Urgency::Interrupt)
                )
                .is_ok()
        );

        let node_only = [ClientRole::Node];
        for kind in [
            StimulusKind::UserText,
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
        ] {
            let error = state
                .validate_client_stimulus(&presence, &node_only, &stimulus(kind, Urgency::Queue))
                .expect_err("a node may not speak");
            assert_eq!(error.reason, ene_domain::types::ErrorReason::Forbidden);
        }

        let error = state
            .validate_client_stimulus(
                &presence,
                &[ClientRole::Presence],
                &stimulus(StimulusKind::NodeEvent, Urgency::Queue),
            )
            .expect_err("only a node reports node events");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::Forbidden);

        let unknown = state
            .validate_client_stimulus(
                &ClientId::from("ghost"),
                &[],
                &stimulus(StimulusKind::UserText, Urgency::Queue),
            )
            .expect_err("nobody is connected");
        assert_eq!(unknown.reason, ene_domain::types::ErrorReason::Unauthorized);
    }

    #[test]
    fn only_the_host_may_send_the_kinds_a_client_does_not_speak() {
        let (mut state, _frames) = state();
        state.connect_client(&hello("desk"));
        let client = ClientId::from("desk");
        let roles = [ClientRole::Presence, ClientRole::Node];

        for kind in [
            StimulusKind::PresenceReturned,
            StimulusKind::TimeIdle,
            StimulusKind::ScheduleDue,
            StimulusKind::WorkFinished,
            StimulusKind::WorkProgress,
            StimulusKind::WorkAsked,
            StimulusKind::InteractionOpened,
            StimulusKind::CompanionRelay,
            StimulusKind::PluginEvent,
        ] {
            assert!(!kind.client_emittable(), "{kind:?}");
            let error = state
                .validate_client_stimulus(&client, &roles, &stimulus(kind, Urgency::Queue))
                .expect_err("only the host emits this kind");
            assert_eq!(error.reason, ene_domain::types::ErrorReason::Forbidden);
        }
        for kind in [
            StimulusKind::UserText,
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::NodeEvent,
        ] {
            assert!(kind.client_emittable(), "{kind:?}");
        }
    }

    #[test]
    fn calling_a_mid_reply_companion_hands_the_turn_over_instead_of_stopping_it() {
        let (mut state, mut frames) = state();
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.connect_client(&hello("desk"));
        state.connect_client(&hello("phone"));
        let utterance_id = UtteranceId::new_uuid();
        let turn = RunningTurn {
            state: ActiveTurnState {
                companion_id: CompanionId::from("ene"),
                turn_id: TurnId::new_uuid(),
                origin_utterance_id: Some(utterance_id.clone()),
                phase: TurnPhase::Speaking,
                buffered_text: String::new(),
            },
            origin_client_id: Some(ClientId::from("desk")),
        };
        let turn_id = turn.state.turn_id.clone();
        state.begin_turn(turn);
        state.turn_text(&turn_id, TurnStreamPhase::Main, "途中まで話した");
        drained(&mut frames);

        let epoch = state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("the phone calls the companion");
        assert_eq!(epoch, 2);

        let running = state
            .active_turn_for(&CompanionId::from("ene"))
            .expect("the turn keeps running");
        assert_eq!(running.phase, TurnPhase::Speaking, "no phase was forced");
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );

        // The new presence redraws the reply: first a cleared display, then the
        // text the turn had already shown, and both only to that presence.
        let sent = drained(&mut frames);
        let deltas: Vec<&TurnDeltaPayload> = sent
            .iter()
            .filter_map(|frame| match &frame.message {
                ServerControlMessage::TurnDelta(delta) => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.len(), 2, "{sent:#?}");
        assert!(deltas[0].cleared, "the display is cleared first");
        assert_eq!(deltas[1].text, "途中まで話した");
        assert_eq!(deltas[1].origin_utterance_id, Some(utterance_id));
        assert!(
            sent.iter().all(|frame| match &frame.message {
                ServerControlMessage::TurnDelta(_) => {
                    frame.to == Some(ClientId::from("phone"))
                }
                _ => frame.to.is_none(),
            }),
            "the redraw goes to the new presence alone: {sent:#?}"
        );
    }

    #[test]
    fn calling_a_companion_that_is_not_replying_hands_nothing_over() {
        let (mut state, mut frames) = state();
        state.connect_client(&hello("desk"));
        drained(&mut frames);
        let epoch = state
            .call_companion(&ClientId::from("desk"), &CompanionId::from("ene"))
            .expect("the desk calls its companion");
        assert_eq!(epoch, 1);
        assert!(
            drained(&mut frames)
                .iter()
                .all(|frame| !matches!(frame.message, ServerControlMessage::TurnDelta(_))),
            "nothing of a reply is drawn when none is running"
        );
    }

    #[test]
    fn the_client_message_index_is_idempotent() {
        let (mut state, _frames) = state();
        let utterance = UtteranceId::new_uuid();
        state.remember_utterance("client-1", &utterance);
        assert_eq!(state.utterance("client-1"), Some(&utterance));
        assert_eq!(state.utterance("client-2"), None);
    }

    #[test]
    fn the_client_message_index_stays_bounded() {
        let (mut state, _frames) = state();
        for index in 0..MAX_REMEMBERED_UTTERANCES + 10 {
            state.remember_utterance(&format!("client-{index}"), &UtteranceId::new_uuid());
        }
        assert_eq!(
            state.utterances.len(),
            MAX_REMEMBERED_UTTERANCES,
            "a host that runs for weeks never grows this map without end"
        );
        assert_eq!(
            state.utterance("client-0"),
            None,
            "the oldest binding is evicted first"
        );
        assert!(
            state
                .utterance(&format!("client-{}", MAX_REMEMBERED_UTTERANCES + 9))
                .is_some(),
            "the newest binding is always remembered"
        );
    }
}
