//! The messages this desktop shows, as pages of history and events arrive.

use ene_rpc::{self as w, message::Role, text_delta::Change};
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub(crate) struct Conversations(HashMap<String, Conversation>);

#[derive(Default)]
pub(crate) struct Conversation {
    messages: BTreeMap<u64, w::Message>,
    /// What there is before them.
    pub earlier: Earlier,
    reply: Option<Reply>,
}

/// The messages before the ones that are here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Earlier {
    /// Nobody has looked yet.
    #[default]
    Unread,
    /// The host was asked for them.
    Reading,
    /// There are more before this position; zero is the end of the conversation.
    Before(u64),
    /// These are all.
    None,
}

/// A reply while it is being written.
struct Reply {
    turn: String,
    text: String,
}

impl Conversations {
    pub(crate) fn of(&self, companion: &str) -> &Conversation {
        static EMPTY: Conversation = Conversation {
            messages: BTreeMap::new(),
            earlier: Earlier::Unread,
            reply: None,
        };
        self.0.get(companion).unwrap_or(&EMPTY)
    }

    fn entry(&mut self, companion: &str) -> &mut Conversation {
        self.0.entry(companion.to_owned()).or_default()
    }

    /// The position to read before, unless there is nothing to read now.
    pub(super) fn reading(&mut self, companion: &str) -> Option<u64> {
        let conversation = self.entry(companion);
        let before = match conversation.earlier {
            Earlier::Unread => 0,
            Earlier::Before(position) => position,
            Earlier::Reading | Earlier::None => return None,
        };
        conversation.earlier = Earlier::Reading;
        Some(before)
    }

    /// Takes in the page that was read, or offers to read it again when it did
    /// not come.
    pub(super) fn read(&mut self, companion: &str, before: u64, page: Option<w::History>) {
        let conversation = self.entry(companion);
        if conversation.earlier != Earlier::Reading {
            return; // the page is of a conversation that is gone by now
        }
        let next = page.as_ref().map_or(before, |page| page.next_before);
        conversation.earlier = match page {
            Some(_) if next == 0 => Earlier::None,
            _ => Earlier::Before(next),
        };
        for message in page.into_iter().flat_map(|page| page.messages) {
            // What arrived meanwhile is newer than the page.
            conversation
                .messages
                .entry(message.position)
                .or_insert(message);
        }
    }

    pub(super) fn said(&mut self, message: w::Message) {
        let conversation = self.entry(&message.companion_id);
        conversation.messages.insert(message.position, message);
    }

    pub(super) fn turn(&mut self, turn: &w::TurnState) {
        let conversation = self.entry(&turn.companion_id);
        let current = conversation.reply.as_ref();
        let current = current.is_some_and(|reply| reply.turn == turn.turn_id);
        match (turn.outcome == w::Outcome::Running, current) {
            (true, false) => {
                conversation.reply = Some(Reply {
                    turn: turn.turn_id.clone(),
                    text: String::new(),
                });
            }
            (false, true) => conversation.reply = None,
            _ => {}
        }
    }

    pub(super) fn streamed(&mut self, delta: &w::TextDelta) {
        let conversation = self.entry(&delta.companion_id);
        let Some(reply) = &mut conversation.reply else {
            return;
        };
        if reply.turn == delta.turn_id {
            match &delta.change {
                Some(Change::Text(text)) => reply.text.push_str(text),
                Some(Change::Cleared(_)) => reply.text.clear(),
                None => {}
            }
        }
    }

    /// Takes the person's message of a turn away and says whether it was here.
    ///
    /// The turn decides, never the position: a newer message may stand where
    /// the taken one did.
    pub(super) fn retract(&mut self, turn: &w::TurnState) -> bool {
        let messages = &mut self.entry(&turn.companion_id).messages;
        let before = messages.len();
        messages.retain(|_, message| message.turn_id != turn.turn_id || message.role != Role::User);
        messages.len() < before
    }

    /// Follows the replies being written as the host has them now, and forgets
    /// the companions that are gone.
    pub(super) fn resume(&mut self, snapshot: &w::Snapshot) {
        let companions = &snapshot.companions;
        self.0
            .retain(|id, _| companions.iter().any(|companion| companion.id == *id));
        for conversation in self.0.values_mut() {
            conversation.reply = None;
        }
        for turn in &snapshot.active_turns {
            self.entry(&turn.companion_id).reply = Some(Reply {
                turn: turn.turn_id.clone(),
                text: turn.partial_text.clone(),
            });
        }
    }
}

impl Conversation {
    /// The reply being written, as far as it is.
    pub(crate) fn reply(&self) -> Option<&str> {
        self.reply.as_ref().map(|reply| reply.text.as_str())
    }

    /// What was said, oldest first.
    pub(crate) fn messages(&self) -> impl DoubleEndedIterator<Item = &w::Message> {
        let messages = self.messages.values();
        messages.filter(|message| message.role != Role::Trigger)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(companion: &str, id: &str, outcome: w::Outcome) -> w::TurnState {
        w::TurnState {
            companion_id: companion.into(),
            turn_id: id.into(),
            outcome: outcome.into(),
            ..Default::default()
        }
    }

    fn delta(companion: &str, id: &str, change: Change) -> w::TextDelta {
        w::TextDelta {
            companion_id: companion.into(),
            turn_id: id.into(),
            change: Some(change),
            ..Default::default()
        }
    }

    fn text(companion: &str, id: &str, text: &str) -> w::TextDelta {
        delta(companion, id, Change::Text(text.into()))
    }

    fn message(turn: &str, position: u64, text: &str) -> w::Message {
        w::Message {
            companion_id: "ene".into(),
            turn_id: turn.into(),
            role: Role::User.into(),
            text: text.into(),
            position,
            ..Default::default()
        }
    }

    fn shown(state: &Conversations) -> Vec<&str> {
        let messages = state.of("ene").messages();
        messages.map(|message| message.text.as_str()).collect()
    }

    #[test]
    fn a_retracted_message_leaves_once_and_takes_no_newer_one_with_it() {
        let mut state = Conversations::default();
        state.said(message("turn-a", 1, "もう一度お願い"));
        let failed = turn("ene", "turn-a", w::Outcome::Failed);
        assert!(state.retract(&failed));
        // The next message stands where the taken one did.
        state.said(message("turn-b", 1, "新しい"));
        assert!(!state.retract(&failed), "it is gone already");
        assert_eq!(shown(&state), ["新しい"]);
    }

    #[test]
    fn concurrent_replies_follow_their_companion_and_turn() {
        let mut state = Conversations::default();
        for (id, words) in [("ene", "One"), ("other", "Two")] {
            state.turn(&turn(id, "previous", w::Outcome::Running));
            state.turn(&turn(id, "current", w::Outcome::Running));
            state.streamed(&text(id, "current", words));
        }
        state.streamed(&text("ene", "previous", "ignored"));
        state.turn(&turn("ene", "previous", w::Outcome::Stopped));
        assert_eq!(state.of("ene").reply(), Some("One"));
        assert_eq!(state.of("other").reply(), Some("Two"));
        state.streamed(&delta("ene", "current", Change::Cleared(Box::default())));
        assert_eq!(state.of("ene").reply(), Some(""));
        state.turn(&turn("ene", "current", w::Outcome::Completed));
        assert_eq!(state.of("ene").reply(), None);
        assert!(state.of("other").reply().is_some());
    }

    #[test]
    fn a_snapshot_takes_up_the_replies_being_written() {
        let mut state = Conversations::default();
        state.turn(&turn("ene", "over", w::Outcome::Running));
        state.said(w::Message {
            companion_id: "deleted".into(),
            ..Default::default()
        });
        let mut snapshot = w::Snapshot {
            companions: vec![w::Companion {
                id: "ene".into(),
                ..Default::default()
            }],
            active_turns: vec![w::ActiveTurn {
                companion_id: "ene".into(),
                turn_id: "current".into(),
                partial_text: "so far".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        state.resume(&snapshot);
        state.streamed(&text("ene", "over", " discarded"));
        state.streamed(&text("ene", "current", " and on"));
        assert_eq!(state.of("ene").reply(), Some("so far and on"));
        assert_eq!(state.of("deleted").messages().count(), 0);
        snapshot.active_turns.clear();
        state.resume(&snapshot);
        assert_eq!(state.of("ene").reply(), None);
    }

    #[test]
    fn earlier_messages_are_read_page_by_page_beside_what_arrives() {
        let mut state = Conversations::default();
        let page = |position, next_before| {
            Some(w::History {
                messages: vec![message("turn", position, "page")],
                next_before,
                ..Default::default()
            })
        };
        assert_eq!(state.reading("ene"), Some(0));
        assert_eq!(state.reading("ene"), None, "one page at a time");
        state.said(message("turn", 10, "live"));
        state.read("ene", 0, page(10, 10));
        assert_eq!(shown(&state), ["live"], "what arrived is newer");

        assert_eq!(state.reading("ene"), Some(10));
        state.read("ene", 10, None);
        assert_eq!(state.of("ene").earlier, Earlier::Before(10), "read again");
        assert_eq!(state.reading("ene"), Some(10));
        state.read("ene", 10, page(5, 0));
        assert_eq!(shown(&state), ["page", "live"]);
        assert_eq!(state.reading("ene"), None, "these are all");

        // A page that was asked for before everything was erased.
        state = Conversations::default();
        state.read("ene", 0, page(3, 0));
        assert_eq!(shown(&state), [""; 0]);
    }
}
