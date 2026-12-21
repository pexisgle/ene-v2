use ene_rpc::{self as w, event::Payload};
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub(super) struct Conversations(HashMap<String, Conversation>);

#[derive(Default)]
pub(super) struct Conversation {
    messages: BTreeMap<u64, w::Message>,
    next_before: Option<u64>,
    reply: Option<Reply>,
}

struct Reply {
    turn: String,
    text: String,
}

/// A failed turn the host took back: its message is no longer part of the
/// conversation, and its words are free to be sent again.
pub(super) struct Retracted {
    pub(super) companion: String,
    pub(super) text: String,
}

impl Conversations {
    pub(super) fn for_companion(&self, id: &str) -> &Conversation {
        static EMPTY: Conversation = Conversation {
            messages: BTreeMap::new(),
            next_before: None,
            reply: None,
        };
        self.0.get(id).unwrap_or(&EMPTY)
    }

    pub(super) fn history(&mut self, companion: String, before: u64, page: w::History) {
        let conversation = self.0.entry(companion).or_default();
        if conversation.next_before.is_none() || conversation.next_before == Some(before) {
            conversation.next_before = Some(page.next_before);
        }
        for message in page.messages {
            conversation
                .messages
                .entry(message.position)
                .or_insert(message);
        }
    }

    // A reply follows its companion and turn even while another pod is selected.
    pub(super) fn apply(&mut self, payload: Payload) {
        match payload {
            Payload::Message(message) => {
                self.0
                    .entry(message.companion_id.clone())
                    .or_default()
                    .messages
                    .insert(message.position, *message);
            }
            Payload::Turn(turn) if turn.outcome == w::Outcome::Running => {
                let conversation = self.0.entry(turn.companion_id).or_default();
                if conversation
                    .reply
                    .as_ref()
                    .is_none_or(|reply| reply.turn != turn.turn_id)
                {
                    conversation.reply = Some(Reply {
                        turn: turn.turn_id,
                        text: String::new(),
                    });
                }
            }
            Payload::Turn(turn) => {
                if let Some(conversation) = self.0.get_mut(&turn.companion_id)
                    && conversation
                        .reply
                        .as_ref()
                        .is_some_and(|reply| reply.turn == turn.turn_id)
                {
                    conversation.reply = None;
                }
            }
            Payload::Delta(delta) => {
                if let Some(reply) = self
                    .0
                    .get_mut(&delta.companion_id)
                    .and_then(|row| row.reply.as_mut())
                    && reply.turn == delta.turn_id
                {
                    if delta.reset {
                        reply.text.clear();
                    } else {
                        reply.text.push_str(&delta.text);
                    }
                }
            }
            _ => {}
        }
    }

    /// Removes the message of a turn the host took back, answering the words to
    /// put in the composer when this client still showed them: its turn failed
    /// before anything answered, so nothing else of it is here.
    pub(super) fn retracted(&mut self, turn: &w::TurnState) -> Option<Retracted> {
        let text = turn
            .retracted_text
            .clone()
            .filter(|text| !text.is_empty())?;
        let conversation = self.0.get_mut(&turn.companion_id)?;
        conversation.retract(&turn.turn_id).then_some(Retracted {
            companion: turn.companion_id.clone(),
            text,
        })
    }

    pub(super) fn disconnect(&mut self) {
        for conversation in self.0.values_mut() {
            conversation.reply = None;
        }
    }

    pub(super) fn restore_snapshot(&mut self, snapshot: &w::Snapshot) {
        self.disconnect();
        for turn in &snapshot.active_turns {
            self.0.entry(turn.companion_id.clone()).or_default().reply = Some(Reply {
                turn: turn.turn_id.clone(),
                text: turn.partial_text.clone(),
            });
        }
        self.0.retain(|id, _| {
            snapshot
                .companions
                .iter()
                .any(|companion| &companion.id == id)
        });
    }
}

impl Conversation {
    pub(super) fn running(&self) -> bool {
        self.reply.is_some()
    }

    pub(super) fn partial(&self) -> &str {
        self.reply.as_ref().map_or("", |reply| reply.text.as_str())
    }

    pub(super) fn messages(&self) -> impl DoubleEndedIterator<Item = &w::Message> {
        self.messages
            .values()
            .filter(|message| message.role != w::message::Role::Trigger)
    }

    pub(super) fn older_before(&self) -> Option<u64> {
        self.next_before.filter(|before| *before != 0)
    }

    pub(super) fn has_history(&self) -> bool {
        !self.messages.is_empty()
    }

    /// Removes the user message of `turn`; `false` when the list holds none, so
    /// a retracted turn that was never shown puts nothing back.
    ///
    /// The turn id decides, never the position: a newer message may already
    /// stand where the taken one did, and an erased history starts again from
    /// the first position.
    pub(super) fn retract(&mut self, turn: &str) -> bool {
        let taken = self
            .messages
            .iter()
            .rev()
            .find(|(_, message)| message.turn_id == turn && message.role == w::message::Role::User)
            .map(|(position, _)| *position);
        taken.is_some_and(|position| self.messages.remove(&position).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(companion: &str, id: &str, outcome: w::Outcome) -> Payload {
        Payload::Turn(Box::new(w::TurnState {
            companion_id: companion.into(),
            turn_id: id.into(),
            outcome: outcome.into(),
            ..Default::default()
        }))
    }

    fn delta(companion: &str, id: &str, text: &str, reset: bool) -> Payload {
        Payload::Delta(Box::new(w::TextDelta {
            companion_id: companion.into(),
            turn_id: id.into(),
            text: text.into(),
            reset,
            ..Default::default()
        }))
    }

    fn message(companion: &str, turn: &str, position: u64, text: &str) -> Payload {
        Payload::Message(Box::new(w::Message {
            id: format!("message-{position}"),
            companion_id: companion.into(),
            turn_id: turn.into(),
            role: w::message::Role::User.into(),
            text: text.into(),
            position,
            ..Default::default()
        }))
    }

    fn taken_back(companion: &str, turn: &str, text: &str) -> w::TurnState {
        w::TurnState {
            companion_id: companion.into(),
            turn_id: turn.into(),
            outcome: w::Outcome::Failed.into(),
            retracted_text: Some(text.into()),
            ..Default::default()
        }
    }

    /// A turn that failed before it answered takes its message out of the list
    /// and gives its words back to be sent again.
    #[test]
    fn a_failed_turns_message_leaves_the_list_and_its_words_come_back() {
        let mut state = Conversations::default();
        state.apply(message("ene", "turn-a", 1, "もう一度お願い"));
        state.apply(turn("ene", "turn-a", w::Outcome::Running));
        let retracted = state
            .retracted(&taken_back("ene", "turn-a", "もう一度お願い"))
            .expect("the message left the history");
        state.apply(turn("ene", "turn-a", w::Outcome::Failed));
        assert_eq!(retracted.companion, "ene");
        assert_eq!(retracted.text, "もう一度お願い");
        assert!(!state.for_companion("ene").has_history());
        assert!(!state.for_companion("ene").running());
    }

    /// The words taken back reach the composer, where they belong to the next
    /// message: whatever was typed since, a composition included, stays.
    #[test]
    fn the_words_taken_back_fill_only_an_empty_composer() {
        let mut state = Conversations::default();
        state.apply(message("ene", "turn-a", 1, "つぎの話"));
        let words = state
            .retracted(&taken_back("ene", "turn-a", "つぎの話"))
            .map(|retracted| retracted.text)
            .expect("the message left the history");
        assert_eq!(words, "つぎの話");
        assert!(
            crate::window::chat::restorable("", false),
            "an empty field takes the words back"
        );
        assert!(
            !crate::window::chat::restorable("入力中", false),
            "what was typed since is the next message"
        );
        assert!(
            !crate::window::chat::restorable("", true),
            "a composition being converted is typing too"
        );
    }

    /// A position a newer message already stands on is not the taken turn's,
    /// and a history that was erased puts nothing back.
    #[test]
    fn a_newer_message_on_the_same_position_stays() {
        let mut state = Conversations::default();
        state.apply(message("ene", "turn-a", 1, "古い"));
        state.apply(message("ene", "turn-b", 1, "新しい"));
        assert!(
            state
                .retracted(&taken_back("ene", "turn-a", "古い"))
                .is_none(),
            "the taken turn's message is already gone"
        );
        assert_eq!(
            state
                .for_companion("ene")
                .messages()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["新しい"]
        );
        state = Conversations::default();
        assert!(
            state
                .retracted(&taken_back("ene", "turn-a", "古い"))
                .is_none(),
            "an erased history holds no message of the turn"
        );
    }

    #[test]
    fn concurrent_replies_follow_their_companion_and_turn() {
        let mut state = Conversations::default();
        for (id, text) in [("ene", "One"), ("other", "Two")] {
            state.apply(turn(id, "previous", w::Outcome::Running));
            state.apply(turn(id, "current", w::Outcome::Running));
            state.apply(delta(id, "current", text, false));
        }
        state.apply(delta("ene", "previous", "ignored", false));
        state.apply(turn("ene", "previous", w::Outcome::Stopped));
        assert_eq!(state.for_companion("ene").partial(), "One");
        assert_eq!(state.for_companion("other").partial(), "Two");
        state.apply(delta("ene", "current", "", true));
        assert_eq!(state.for_companion("ene").partial(), "");
        assert!(state.for_companion("ene").running());
        state.apply(turn("ene", "current", w::Outcome::Completed));
        assert!(!state.for_companion("ene").running());
        assert!(state.for_companion("other").running());
        state.disconnect();
        assert!(!state.for_companion("other").running());
    }

    #[test]
    fn reconnect_restores_the_reply_and_accepts_subsequent_deltas() {
        let mut state = Conversations::default();
        state.apply(turn("ene", "current", w::Outcome::Running));
        state.apply(delta("ene", "current", "first", false));
        state.disconnect();
        assert!(!state.for_companion("ene").running());

        let mut snapshot = w::Snapshot {
            companions: vec![w::Companion {
                id: "ene".into(),
                ..Default::default()
            }],
            active_turns: vec![w::ActiveTurn {
                companion_id: "ene".into(),
                turn_id: "current".into(),
                partial_text: "first during disconnect".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        state.restore_snapshot(&snapshot);
        assert!(state.for_companion("ene").running());
        state.apply(delta("ene", "previous", " discarded", false));
        state.apply(delta("ene", "current", " after reconnect", false));
        assert_eq!(
            state.for_companion("ene").partial(),
            "first during disconnect after reconnect"
        );
        assert!(state.for_companion("ene").running());

        snapshot.active_turns.clear();
        state.restore_snapshot(&snapshot);
        assert!(!state.for_companion("ene").running());
    }

    #[test]
    fn history_pages_do_not_overwrite_live_messages_or_reset_pagination() {
        let mut state = Conversations::default();
        let mut row = w::Message {
            companion_id: "ene".into(),
            position: 10,
            text: "live".into(),
            ..Default::default()
        };
        state.apply(Payload::Message(Box::new(row.clone())));
        row.text = "page".into();
        for (before, next_before) in [(0, 10), (10, 5), (0, 10)] {
            state.history(
                "ene".into(),
                before,
                w::History {
                    messages: vec![row.clone()],
                    next_before,
                    ..Default::default()
                },
            );
        }
        assert_eq!(state.for_companion("ene").older_before(), Some(5));
        assert_eq!(
            state
                .for_companion("ene")
                .messages()
                .next()
                .map(|row| row.text.as_str()),
            Some("live")
        );
    }
}
