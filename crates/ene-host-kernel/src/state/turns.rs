//! The turn half of the core state: the turns in flight, the history
//! notifications, and the frames those transitions send.

use super::payload::{chat_payload, turn_delta, turn_state};
use super::{CoreState, RunningTurn};
use ene_domain::{
    expression::Expression,
    id::{CompanionId, TurnId},
};
use ene_protocol::control::{
    ActiveTurnState, ServerControlMessage, TurnExpressionPayload, TurnFailure, TurnPhase,
};
use ene_store::timeline::StoredMessage;

impl CoreState {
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
    /// is on. A companion nobody holds draws nothing, though its text is kept.
    pub fn turn_text(&mut self, turn_id: &TurnId, text: &str) {
        let Some(turn) = self.active_turns.get_mut(turn_id) else {
            return;
        };
        turn.state.buffered_text.push_str(text);
        let companion_id = turn.state.companion_id.clone();
        let message = turn_delta(turn, text.to_owned(), false);
        self.send_to_holder(&companion_id, ServerControlMessage::TurnDelta(message));
    }

    /// Sends the expressions a turn just played to the presence its companion is
    /// on, and to nobody while it is on none.
    pub fn turn_expressions(&mut self, turn_id: &TurnId, expressions: Vec<Expression>) {
        let Some(turn) = self.active_turns.get(turn_id) else {
            return;
        };
        let companion_id = turn.state.companion_id.clone();
        let message = TurnExpressionPayload {
            companion_id: companion_id.clone(),
            turn_id: turn_id.clone(),
            origin_utterance_id: turn.state.origin_utterance_id.clone(),
            expressions,
        };
        self.send_to_holder(&companion_id, ServerControlMessage::TurnExpression(message));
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

    /// Every turn in flight, in turn id order.
    pub fn active_turns(&self) -> Vec<ActiveTurnState> {
        self.active_turns
            .values()
            .map(|turn| turn.state.clone())
            .collect()
    }

    /// Whether one companion has a turn in flight right now.
    pub fn has_active_turn(&self, companion_id: &CompanionId) -> bool {
        self.active_turns
            .values()
            .any(|turn| &turn.state.companion_id == companion_id)
    }
}
