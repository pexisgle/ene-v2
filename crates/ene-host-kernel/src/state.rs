//! The pure core state machine: clients, exclusive companion residency, active
//! turns and the resumable event ring.
//!
//! Every method here is synchronous, deterministic and does no IO, so the whole
//! attention layer is testable in milliseconds. A transition returns the events
//! it appended, and the same events stay in the ring so a reconnecting client
//! can resume from `last_seq`. There is no arbitrary closure actor: callers
//! drive [`CoreState`] through typed [`CoreCommand`]s or the named transitions.

use crate::error::{KernelError, KernelResult};
use ene_domain::{
    expression::Expression,
    id::{ClientId, CompanionId, TurnId, UtteranceId},
    safety::{Stimulus, StimulusKind},
    types::{BodyCatalog, ClientRole, ToolDef},
};
use ene_store::timeline::StoredMessage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// How many resumed events the ring keeps before it asks for a snapshot.
pub const EVENT_RING_CAPACITY: usize = 512;
/// How many client messages are kept for a resend, so a host that runs for weeks
/// never grows its memory with the messages it has already answered.
pub const MAX_REMEMBERED_UTTERANCES: usize = 1_024;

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
    pub session_id: String,
    pub label: String,
    pub roles: Vec<ClientRole>,
    pub presence: Option<PresenceDeclaration>,
    pub node: Option<NodeDeclaration>,
}

/// A client holding the `presence` role.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectedPresence {
    pub client_id: ClientId,
    pub session_id: String,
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

/// The phase of a turn, as the person experiences it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    QuickReply,
    Thinking,
    Speaking,
    Completed,
    Stopped,
    Failed,
    /// The turn stood aside for another companion. Nothing of it is recorded
    /// in the timeline.
    Yielded,
}

/// Which half of a reply a streamed delta belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaPhase {
    QuickReply,
    Main,
}

/// Why a turn ended without an answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnFailure {
    /// The stable reason a client translates.
    pub kind: ene_domain::types::ErrorReason,
    /// One sentence for the log.
    pub reason: String,
    /// What to put back in the input box, when the message was taken back.
    pub retracted_text: Option<String>,
}

/// One turn in flight.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveTurn {
    pub turn_id: TurnId,
    pub companion_id: CompanionId,
    pub origin_utterance_id: Option<UtteranceId>,
    pub origin_client_id: Option<ClientId>,
    pub presence_epoch: u64,
    pub phase: TurnPhase,
    pub buffered_text: String,
}

/// A reply that was in flight when the person called its companion to another
/// presence. The turn keeps running; this is what the new presence needs to
/// draw the part already produced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnHandoff {
    pub turn_id: TurnId,
    pub origin_utterance_id: Option<UtteranceId>,
    /// The text the turn had already shown before it moved.
    pub buffered_text: String,
}

/// What one `companion.call` changed: where the companion lives now and, when
/// it was mid-reply, the turn that moved with it.
#[derive(Clone, Debug, PartialEq)]
pub struct CompanionCall {
    pub presence_epoch: u64,
    pub events: Vec<SequencedEvent>,
    /// The turn that followed the companion, when one was running.
    pub handoff: Option<TurnHandoff>,
}

/// One thing the host tells every connected client.
///
/// `ChatMessage` carries a whole stored message so a client can draw it without
/// a second read; boxing it would allocate on every message and change the wire
/// shape for no gain, since every event already travels through the ring and the
/// broadcast channel by value.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum KernelEvent {
    ClientConnected {
        client_id: ClientId,
        roles: Vec<ClientRole>,
    },
    ClientUpdated {
        client_id: ClientId,
        roles: Vec<ClientRole>,
    },
    ClientDisconnected {
        client_id: ClientId,
    },
    CompanionPlaced {
        companion_id: CompanionId,
        presence_client_id: ClientId,
        presence_epoch: u64,
    },
    CompanionDismissed {
        companion_id: CompanionId,
        presence_epoch: u64,
    },
    VoiceFloor {
        client_id: Option<ClientId>,
    },
    TurnState {
        companion_id: CompanionId,
        turn_id: TurnId,
        phase: TurnPhase,
        failure: Option<TurnFailure>,
    },
    TurnDelta {
        companion_id: CompanionId,
        turn_id: TurnId,
        phase: DeltaPhase,
        text: String,
    },
    TurnExpression {
        companion_id: CompanionId,
        turn_id: TurnId,
        expressions: Vec<Expression>,
    },
    ChatMessage {
        message: StoredMessage,
    },
    HistoryErased {
        companion_id: Option<CompanionId>,
    },
}

/// One event with the delivery sequence a reconnecting client resumes from.
#[derive(Clone, Debug, PartialEq)]
pub struct SequencedEvent {
    pub seq: u64,
    pub event: KernelEvent,
}

/// One typed transition of [`CoreState`].
#[derive(Clone, Debug, PartialEq)]
pub enum CoreCommand {
    ConnectClient(ClientHello),
    UpdateClient(ClientHello),
    DisconnectClient(ClientId),
    CallCompanion {
        client_id: ClientId,
        companion_id: CompanionId,
    },
    DismissCompanion {
        client_id: ClientId,
        companion_id: CompanionId,
    },
    BeginTurn(ActiveTurn),
    SetTurnPhase {
        turn_id: TurnId,
        phase: TurnPhase,
    },
    EndTurn(TurnId),
}

/// The pure core state: who is connected, where each companion lives, and which
/// turns are in flight.
#[derive(Debug)]
pub struct CoreState {
    session_id: String,
    presences: BTreeMap<ClientId, ConnectedPresence>,
    nodes: BTreeMap<ClientId, ConnectedNode>,
    residency: BTreeMap<CompanionId, CompanionResidency>,
    voice_floor_client_id: Option<ClientId>,
    active_turns: BTreeMap<TurnId, ActiveTurn>,
    /// The client message each utterance id answers, oldest first, so a resend
    /// is recognised while the binding stays bounded.
    utterances: VecDeque<(String, UtteranceId)>,
    event_seq: u64,
    event_ring: VecDeque<SequencedEvent>,
}

impl CoreState {
    /// An empty state for one host session.
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            presences: BTreeMap::new(),
            nodes: BTreeMap::new(),
            residency: BTreeMap::new(),
            voice_floor_client_id: None,
            active_turns: BTreeMap::new(),
            utterances: VecDeque::new(),
            event_seq: 0,
            event_ring: VecDeque::new(),
        }
    }

    /// The host session a resumable `last_seq` belongs to.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The newest delivered sequence.
    pub fn last_seq(&self) -> u64 {
        self.event_seq
    }

    /// Applies one typed command and answers the events it appended.
    pub fn apply(&mut self, command: CoreCommand) -> KernelResult<Vec<SequencedEvent>> {
        match command {
            CoreCommand::ConnectClient(hello) => Ok(self.connect_client(&hello)),
            CoreCommand::UpdateClient(hello) => Ok(self.update_client(&hello)),
            CoreCommand::DisconnectClient(client_id) => Ok(self.disconnect_client(&client_id)),
            CoreCommand::CallCompanion {
                client_id,
                companion_id,
            } => self
                .call_companion(&client_id, &companion_id)
                .map(|call| call.events),
            CoreCommand::DismissCompanion {
                client_id,
                companion_id,
            } => self.dismiss_companion(&client_id, &companion_id),
            CoreCommand::BeginTurn(turn) => Ok(self.begin_turn(turn)),
            CoreCommand::SetTurnPhase { turn_id, phase } => {
                Ok(self.set_turn_phase(&turn_id, phase))
            }
            CoreCommand::EndTurn(turn_id) => {
                self.end_turn(&turn_id);
                Ok(Vec::new())
            }
        }
    }

    /// Registers what a client declares. A reconnect never takes a companion
    /// away from the presence the person last called it to.
    pub fn connect_client(&mut self, hello: &ClientHello) -> Vec<SequencedEvent> {
        let client_id = hello.client_id.clone();
        let mut events = Vec::new();
        self.store_presence(hello);
        self.store_node(hello);
        events.push(self.push_event(KernelEvent::ClientConnected {
            client_id: client_id.clone(),
            roles: hello.roles.clone(),
        }));
        if hello.presence.is_some() {
            events.extend(self.refresh_voice_floor());
        }
        events
    }

    /// Replaces what a connected client declares. The companion stays where it
    /// is: only `companion.call` moves it.
    pub fn update_client(&mut self, hello: &ClientHello) -> Vec<SequencedEvent> {
        let client_id = hello.client_id.clone();
        self.store_presence(hello);
        self.store_node(hello);
        let mut events = vec![self.push_event(KernelEvent::ClientUpdated {
            client_id: client_id.clone(),
            roles: hello.roles.clone(),
        })];
        if hello
            .presence
            .as_ref()
            .is_none_or(|body| !body.audio_output)
        {
            events.extend(self.refresh_voice_floor());
        }
        events
    }

    /// Forgets a client. The companions that were on it keep their timeline and
    /// become placeable again, without being dismissed.
    pub fn disconnect_client(&mut self, client_id: &ClientId) -> Vec<SequencedEvent> {
        self.presences.remove(client_id);
        self.nodes.remove(client_id);
        let mut events = vec![self.push_event(KernelEvent::ClientDisconnected {
            client_id: client_id.clone(),
        })];
        events.extend(self.refresh_voice_floor());
        events
    }

    /// Gives one companion that no presence holds to this presence.
    pub fn place_companion_if_unheld(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> Vec<SequencedEvent> {
        if !self.presences.contains_key(client_id) {
            return Vec::new();
        }
        let Some(residency) = self.residency.get_mut(companion_id) else {
            return Vec::new();
        };
        if residency.presence_client_id.is_some() || residency.dismissed {
            return Vec::new();
        }
        residency.presence_client_id = Some(client_id.clone());
        residency.presence_epoch = residency.presence_epoch.saturating_add(1);
        let presence_epoch = residency.presence_epoch;
        vec![self.push_event(KernelEvent::CompanionPlaced {
            companion_id: companion_id.clone(),
            presence_client_id: client_id.clone(),
            presence_epoch,
        })]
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
        true
    }

    /// Moves a companion to the presence the person just called it to.
    ///
    /// A reply already in flight is never cut short: the turn continues on the
    /// new presence, with its epoch moved over, and the part it had already
    /// shown is handed back so the new presence can draw it.
    pub fn call_companion(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<CompanionCall> {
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
        let handoff = self.move_active_turn(companion_id, epoch);
        Ok(CompanionCall {
            presence_epoch: epoch,
            events: vec![self.push_event(KernelEvent::CompanionPlaced {
                companion_id: companion_id.clone(),
                presence_client_id: client_id.clone(),
                presence_epoch: epoch,
            })],
            handoff,
        })
    }

    /// Points a running turn at the presence its companion just moved to and
    /// answers what the new presence must be told, when a turn was running.
    fn move_active_turn(
        &mut self,
        companion_id: &CompanionId,
        presence_epoch: u64,
    ) -> Option<TurnHandoff> {
        let turn = self
            .active_turns
            .values_mut()
            .find(|turn| &turn.companion_id == companion_id)?;
        turn.presence_epoch = presence_epoch;
        Some(TurnHandoff {
            turn_id: turn.turn_id.clone(),
            origin_utterance_id: turn.origin_utterance_id.clone(),
            buffered_text: turn.buffered_text.clone(),
        })
    }

    /// Puts a companion to rest: it appears on no presence until called again.
    pub fn dismiss_companion(
        &mut self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<Vec<SequencedEvent>> {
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
        Ok(vec![self.push_event(KernelEvent::CompanionDismissed {
            companion_id: companion_id.clone(),
            presence_epoch: epoch,
        })])
    }

    /// Sets where a companion lives without emitting an event, for loading the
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

    /// Forgets a companion that was deleted.
    pub fn forget_companion(&mut self, companion_id: &CompanionId) {
        self.residency.remove(companion_id);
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

    /// The events a reconnecting client still needs, or `None` when the ring no
    /// longer covers `last_seq` and a snapshot is the honest answer.
    pub fn events_since(&self, session_id: &str, last_seq: u64) -> Option<Vec<SequencedEvent>> {
        if session_id != self.session_id {
            return None;
        }
        if last_seq >= self.event_seq {
            return Some(Vec::new());
        }
        let oldest = self.event_ring.front()?.seq;
        if last_seq.saturating_add(1) < oldest {
            return None;
        }
        Some(
            self.event_ring
                .iter()
                .filter(|event| event.seq > last_seq)
                .cloned()
                .collect(),
        )
    }

    /// Appends one event to the ring and answers it with its sequence.
    pub fn push_event(&mut self, event: KernelEvent) -> SequencedEvent {
        self.event_seq = self.event_seq.saturating_add(1);
        let sequenced = SequencedEvent {
            seq: self.event_seq,
            event,
        };
        if self.event_ring.len() == EVENT_RING_CAPACITY {
            self.event_ring.pop_front();
        }
        self.event_ring.push_back(sequenced.clone());
        sequenced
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

    /// Registers a turn that is starting.
    pub fn begin_turn(&mut self, turn: ActiveTurn) -> Vec<SequencedEvent> {
        let (companion_id, turn_id, phase) =
            (turn.companion_id.clone(), turn.turn_id.clone(), turn.phase);
        self.active_turns.insert(turn_id.clone(), turn);
        vec![self.push_event(KernelEvent::TurnState {
            companion_id,
            turn_id,
            phase,
            failure: None,
        })]
    }

    /// Moves a running turn to its next phase.
    pub fn set_turn_phase(&mut self, turn_id: &TurnId, phase: TurnPhase) -> Vec<SequencedEvent> {
        let Some(turn) = self.active_turns.get_mut(turn_id) else {
            return Vec::new();
        };
        turn.phase = phase;
        let companion_id = turn.companion_id.clone();
        vec![self.push_event(KernelEvent::TurnState {
            companion_id,
            turn_id: turn_id.clone(),
            phase,
            failure: None,
        })]
    }

    /// Records already-shown text of a running turn, so a client resuming a
    /// snapshot can draw it.
    pub fn buffer_turn_text(&mut self, turn_id: &TurnId, text: &str) {
        if let Some(turn) = self.active_turns.get_mut(turn_id) {
            turn.buffered_text.push_str(text);
        }
    }

    /// Removes a finished turn.
    pub fn end_turn(&mut self, turn_id: &TurnId) -> Option<ActiveTurn> {
        self.active_turns.remove(turn_id)
    }

    /// The turn one companion is answering right now.
    pub fn active_turn_for(&self, companion_id: &CompanionId) -> Option<&ActiveTurn> {
        self.active_turns
            .values()
            .find(|turn| &turn.companion_id == companion_id)
    }

    /// Every turn in flight, in turn id order.
    pub fn active_turns(&self) -> impl Iterator<Item = &ActiveTurn> {
        self.active_turns.values()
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
                session_id: hello.session_id.clone(),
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

    fn refresh_voice_floor(&mut self) -> Vec<SequencedEvent> {
        let current_is_audible = self
            .voice_floor_client_id
            .as_ref()
            .and_then(|client_id| self.presences.get(client_id))
            .is_some_and(|presence| presence.audio_output);
        if current_is_audible {
            return Vec::new();
        }
        let next = self
            .presences
            .values()
            .find(|presence| presence.audio_output)
            .map(|presence| presence.client_id.clone());
        if next == self.voice_floor_client_id {
            return Vec::new();
        }
        self.voice_floor_client_id = next.clone();
        vec![self.push_event(KernelEvent::VoiceFloor { client_id: next })]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::types::Urgency;

    fn hello(client_id: &str) -> ClientHello {
        ClientHello {
            client_id: ClientId::from(client_id),
            session_id: "session-1".to_owned(),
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

    #[test]
    fn a_called_companion_moves_and_never_splits() {
        let mut state = CoreState::new("s");
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.connect_client(&hello("desk"));
        state.connect_client(&hello("phone"));

        assert_eq!(state.companions_on(&ClientId::from("phone")), Vec::new());
        let events = state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("presence may call")
            .events;
        assert!(matches!(
            events[0].event,
            KernelEvent::CompanionPlaced {
                presence_epoch: 2,
                ..
            }
        ));
        assert_eq!(state.companions_on(&ClientId::from("desk")), Vec::new());
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );
    }

    #[test]
    fn reconnecting_never_steals_a_companion() {
        let mut state = CoreState::new("s");
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("phone")),
            4,
            false,
        );
        state.connect_client(&hello("desk"));
        state.place_companion_if_unheld(&ClientId::from("desk"), &CompanionId::from("ene"));

        assert_eq!(state.companions_on(&ClientId::from("desk")), Vec::new());
        assert_eq!(holds(&state, "ene"), (Some(ClientId::from("phone")), false));
    }

    #[test]
    fn an_unheld_companion_lands_on_the_next_presence() {
        let mut state = CoreState::new("s");
        state.set_residency(CompanionId::from("ene"), None, 2, false);
        state.set_residency(
            CompanionId::from("shizuku"),
            Some(ClientId::from("phone")),
            3,
            false,
        );
        state.connect_client(&hello("desk"));
        for companion_id in ["ene", "shizuku"] {
            state.place_companion_if_unheld(
                &ClientId::from("desk"),
                &CompanionId::from(companion_id),
            );
        }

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
        let mut state = CoreState::new("s");
        state.set_residency(CompanionId::from("ene"), None, 0, false);
        let mut node = hello("raspi");
        node.presence = None;
        node.node = Some(NodeDeclaration::default());
        node.roles = vec![ClientRole::Node];
        state.connect_client(&node);
        state.place_companion_if_unheld(&ClientId::from("raspi"), &CompanionId::from("ene"));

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
        let mut state = CoreState::new("s");
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.connect_client(&hello("desk"));

        let events = state
            .dismiss_companion(&ClientId::from("desk"), &CompanionId::from("ene"))
            .expect("the holder may dismiss");
        assert!(matches!(
            events[0].event,
            KernelEvent::CompanionDismissed {
                presence_epoch: 2,
                ..
            }
        ));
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
        let mut state = CoreState::new("s");
        state.connect_client(&hello("desk"));
        state.connect_client(&hello("phone"));
        let error = state
            .dismiss_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect_err("nobody holds it");
        assert_eq!(error.reason, ene_domain::types::ErrorReason::Conflict);
    }

    #[test]
    fn disconnecting_frees_the_companion_without_dismissing_it() {
        let mut state = CoreState::new("s");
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
        let mut state = CoreState::new("s");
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
    fn the_ring_resumes_inside_its_window_and_asks_for_a_snapshot_outside() {
        let mut state = CoreState::new("s1");
        for index in 0..(EVENT_RING_CAPACITY + 4) {
            state.push_event(KernelEvent::ClientDisconnected {
                client_id: ClientId::from(format!("c{index}")),
            });
        }
        assert_eq!(state.last_seq(), 516);

        let oldest = 516 - EVENT_RING_CAPACITY as u64;
        assert!(state.events_since("s1", oldest).is_some());
        assert!(state.events_since("s1", oldest - 1).is_none());
        assert!(state.events_since("another-session", 516).is_none());

        let resumed = state.events_since("s1", 515).expect("still covered");
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].seq, 516);
        assert_eq!(state.events_since("s1", 516), Some(Vec::new()));
    }

    #[test]
    fn stimulus_kinds_are_checked_against_the_sender_role() {
        let mut state = CoreState::new("s");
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
        let mut state = CoreState::new("s");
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
    fn a_stimulus_may_not_be_more_urgent_than_its_kind_allows() {
        let mut state = CoreState::new("s");
        state.connect_client(&hello("desk"));
        let client = ClientId::from("desk");
        let roles = [ClientRole::Presence, ClientRole::Node];

        for (kind, too_urgent, allowed) in [
            (
                StimulusKind::PresenceObservation,
                Urgency::Interrupt,
                Urgency::Queue,
            ),
            (
                StimulusKind::PresenceTouch,
                Urgency::Queue,
                Urgency::DropIfBusy,
            ),
            (StimulusKind::NodeEvent, Urgency::Interrupt, Urgency::Queue),
        ] {
            let error = state
                .validate_client_stimulus(&client, &roles, &stimulus(kind, too_urgent))
                .expect_err("nothing below the person may ask for more");
            assert_eq!(
                error.reason,
                ene_domain::types::ErrorReason::InvalidInput,
                "{kind:?}"
            );
            assert_eq!(error.field.as_deref(), Some("urgency"));
            assert!(
                state
                    .validate_client_stimulus(&client, &roles, &stimulus(kind, allowed))
                    .is_ok(),
                "{kind:?} may ask for {allowed:?}"
            );
            assert_eq!(kind.max_urgency(), allowed, "{kind:?}");
        }
    }

    #[test]
    fn a_turn_moves_through_its_phases() {
        let mut state = CoreState::new("s");
        let turn = ActiveTurn {
            turn_id: TurnId::new_uuid(),
            companion_id: CompanionId::from("ene"),
            origin_utterance_id: Some(UtteranceId::new_uuid()),
            origin_client_id: Some(ClientId::from("desk")),
            presence_epoch: 1,
            phase: TurnPhase::Thinking,
            buffered_text: String::new(),
        };
        let turn_id = turn.turn_id.clone();
        assert_eq!(state.begin_turn(turn).len(), 1);
        state.set_turn_phase(&turn_id, TurnPhase::Speaking);
        state.buffer_turn_text(&turn_id, "こんにちは");
        let active = state
            .active_turn_for(&CompanionId::from("ene"))
            .expect("running");
        assert_eq!(active.phase, TurnPhase::Speaking);
        assert_eq!(active.buffered_text, "こんにちは");
        assert_eq!(
            state.set_turn_phase(&turn_id, TurnPhase::Yielded).len(),
            1,
            "a turn may stand aside for another companion"
        );
        assert_eq!(
            state
                .active_turn_for(&CompanionId::from("ene"))
                .expect("running")
                .phase,
            TurnPhase::Yielded
        );
        assert!(state.end_turn(&turn_id).is_some());
        assert!(state.active_turn_for(&CompanionId::from("ene")).is_none());
    }

    #[test]
    fn calling_a_mid_reply_companion_hands_the_turn_over_instead_of_stopping_it() {
        let mut state = CoreState::new("s");
        state.set_residency(
            CompanionId::from("ene"),
            Some(ClientId::from("desk")),
            1,
            false,
        );
        state.connect_client(&hello("desk"));
        state.connect_client(&hello("phone"));
        let utterance_id = UtteranceId::new_uuid();
        let turn = ActiveTurn {
            turn_id: TurnId::new_uuid(),
            companion_id: CompanionId::from("ene"),
            origin_utterance_id: Some(utterance_id.clone()),
            origin_client_id: Some(ClientId::from("desk")),
            presence_epoch: 1,
            phase: TurnPhase::Speaking,
            buffered_text: String::new(),
        };
        let turn_id = turn.turn_id.clone();
        state.begin_turn(turn);
        state.buffer_turn_text(&turn_id, "途中まで話した");

        let call = state
            .call_companion(&ClientId::from("phone"), &CompanionId::from("ene"))
            .expect("the phone calls the companion");
        assert_eq!(call.presence_epoch, 2);
        let handoff = call.handoff.expect("the running turn hands over");
        assert_eq!(handoff.turn_id, turn_id);
        assert_eq!(handoff.origin_utterance_id, Some(utterance_id));
        assert_eq!(handoff.buffered_text, "途中まで話した");

        let running = state
            .active_turn_for(&CompanionId::from("ene"))
            .expect("the turn keeps running");
        assert_eq!(running.phase, TurnPhase::Speaking, "no phase was forced");
        assert_eq!(running.presence_epoch, 2, "the turn follows its companion");
        assert_eq!(
            state.companions_on(&ClientId::from("phone")),
            vec![CompanionId::from("ene")]
        );
    }

    #[test]
    fn calling_a_companion_that_is_not_replying_hands_nothing_over() {
        let mut state = CoreState::new("s");
        state.connect_client(&hello("desk"));
        let call = state
            .call_companion(&ClientId::from("desk"), &CompanionId::from("ene"))
            .expect("the desk calls its companion");
        assert_eq!(call.handoff, None);
        assert_eq!(call.presence_epoch, 1);
    }

    #[test]
    fn the_client_message_index_is_idempotent() {
        let mut state = CoreState::new("s");
        let utterance = UtteranceId::new_uuid();
        state.remember_utterance("client-1", &utterance);
        assert_eq!(state.utterance("client-1"), Some(&utterance));
        assert_eq!(state.utterance("client-2"), None);
    }

    #[test]
    fn the_client_message_index_stays_bounded() {
        let mut state = CoreState::new("s");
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
