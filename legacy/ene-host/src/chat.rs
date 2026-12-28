//! The dialogue turn: why it started, what it answers, and what it shows, says
//! and keeps.
//!
//! A turn is one [`Dialogue`], held by the actor's [`Turn`] while it lasts.
//! Everything that differs between turns is derived from the [`Cause`] it started
//! with, and every change to it happens on the actor, in one call, after checking
//! the dialogue is still current.

mod delivery;
mod draft;
mod plan;
mod tools;
mod turn;

pub(crate) use draft::Draft;
pub(crate) use tools::check_tool;

use crate::{
    actor::{Actor, id, now},
    error::invalid,
    journal::{self, Entry},
    voice::latency::TurnClock,
};
use anyhow::Result;
use ene_core::{
    conversation::{Message, Role},
    event::Event,
    policy::Scope,
};
use ene_rpc::{self as w, event::Payload, text_delta::Change};
use std::{collections::HashMap, sync::Arc};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

/// Why a turn started, which decides everything that differs between turns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// A message the person typed.
    Typed,
    /// Words the microphone heard; `alone` when one companion alone heard them.
    Spoken { alone: bool },
    /// A host event the companion is told about.
    Event,
    /// A scheduled request, the only event that may act.
    Schedule,
}

/// One dialogue turn in flight, and what it answers.
pub(crate) struct Dialogue {
    pub companion: String,
    pub turn: String,
    /// What this turn answers: the person's words, or the host event that
    /// started it, which its journal keeps as the turn's trigger.
    pub input: String,
    pub cause: Cause,
    /// The timings of a spoken turn, and a clock that times nothing otherwise.
    pub clock: TurnClock,
    pub cancel: CancellationToken,
}

impl Dialogue {
    /// The person's own words, when the turn answers them: a host event is no
    /// dialogue of theirs.
    pub(crate) fn direct(&self) -> Option<&str> {
        matches!(self.cause, Cause::Typed | Cause::Spoken { .. }).then_some(&self.input)
    }

    /// What the turn answers, as its history keeps it: nothing for the person's
    /// own words, which are in the history before the turn starts, and the
    /// event or the schedule that started it otherwise.
    pub(crate) fn trigger(&self) -> Option<Message> {
        self.direct()
            .is_none()
            .then(|| new_message(&self.turn, Role::Trigger, self.input.clone()))
    }
}

/// One dialogue turn as the actor holds it while it lasts.
pub(crate) struct Turn {
    pub dialogue: Arc<Dialogue>,
    /// What the turn has shown and not yet journalled.
    pub partial_text: String,
    /// Whether the turn has shown, said or done something. Until then, what the
    /// speaker goes on to say is still the same input.
    pub answered: bool,
}

impl Turn {
    pub(crate) fn new(dialogue: Arc<Dialogue>) -> Self {
        Self {
            dialogue,
            partial_text: String::new(),
            answered: false,
        }
    }
}

/// What the host holds of every companion's conversation, by its id: at most one
/// of each.
#[derive(Default)]
pub(crate) struct Conversations {
    pub turns: HashMap<String, Turn>,
    /// The reflection each one runs. Letting go of its guard stops it, so one
    /// whose conversation is gone writes nothing.
    pub reflecting: HashMap<String, DropGuard>,
    /// The remark the hooks are choosing for each one, stopped the same way.
    pub reacting: HashMap<String, DropGuard>,
    /// When the person last spoke to each one.
    pub talked: HashMap<String, Instant>,
    /// When each one last reacted to a touch.
    pub touched: HashMap<String, Instant>,
}

impl Conversations {
    /// Lets go of everything held of one companion, which stops what it was in
    /// the middle of.
    pub(crate) fn forget(&mut self, companion: &str) {
        self.turns.remove(companion);
        self.reflecting.remove(companion);
        self.reacting.remove(companion);
        self.talked.remove(companion);
        self.touched.remove(companion);
    }
}

impl Actor {
    pub(crate) async fn send(&mut self, request: w::SendRequest) -> Result<w::Receipt> {
        let companion = self.companion(&request.companion_id).await?;
        Self::validate_input(&request.text)?;
        if request.message_id.len() > 128 {
            return Err(invalid("message id too long"));
        }
        let client_id = Some(request.message_id).filter(|id| !id.is_empty());
        if let Some(client_id) = &client_id
            && let Some(id) =
                journal::sent(&mut *self.db.acquire().await?, &companion.id, client_id).await?
        {
            return Ok(w::Receipt {
                id,
                ..Default::default()
            });
        }
        let turn = id();
        let message = Message {
            id: turn.clone(),
            ..new_message(&turn, Role::User, request.text.clone())
        };
        self.append_message(&companion.id, message, client_id)
            .await?;
        // The message is kept now, and sending it again only answers this
        // receipt, so nothing below may fail the call.
        crate::approval::answer_in_conversation(self, &companion.id, &request.text).await;
        // A typed message interrupts the voice at once, with no backchannel check.
        crate::voice::stop_speech(self, &companion.id);
        let dialogue = self.dialogue(&companion.id, turn.clone(), request.text, Cause::Typed);
        turn::start(self, dialogue, None).await;
        Ok(w::Receipt {
            id: turn,
            ..Default::default()
        })
    }

    /// A new dialogue of `companion`, which nobody times.
    pub(crate) fn dialogue(
        &self,
        companion: &str,
        turn: String,
        input: String,
        cause: Cause,
    ) -> Dialogue {
        Dialogue {
            companion: companion.to_owned(),
            turn,
            input,
            cause,
            clock: TurnClock::default(),
            cancel: self.host.shutdown.child_token(),
        }
    }

    fn validate_input(text: &str) -> Result<()> {
        if text.trim().is_empty() || text.encode_utf16().nth(32_000).is_some() {
            return Err(invalid("invalid dialogue input size"));
        }
        Ok(())
    }

    /// Starts a turn for an event that is kept nowhere: one that arrives while
    /// its companion is answering something else is dropped, never queued in
    /// front of that turn. Answers whether it started one.
    pub(crate) async fn trigger(&mut self, companion_id: &str, text: String) -> Result<bool> {
        if self.conversations.turns.contains_key(companion_id) {
            return Ok(false);
        }
        self.companion(companion_id).await?;
        let dialogue = self.dialogue(companion_id, id(), text, Cause::Event);
        turn::start(self, dialogue, None).await;
        Ok(true)
    }

    /// Starts the turn of every companion that heard `text`, all under one id.
    /// The draft goes to the turn it was made for.
    pub(crate) async fn send_group(
        &mut self,
        companions: &[w::Companion],
        text: String,
        clock: TurnClock,
        mut draft: Option<Draft>,
    ) -> Result<String> {
        Self::validate_input(&text)?;
        let group = id();
        let cause = Cause::Spoken {
            alone: companions.len() == 1,
        };
        for companion in companions {
            let input = self.hear(&companion.id, &group, &text).await?;
            crate::approval::answer_in_conversation(self, &companion.id, &text).await;
            let dialogue = Dialogue {
                clock,
                ..self.dialogue(&companion.id, group.clone(), input, cause)
            };
            turn::start(self, dialogue, draft.take()).await;
        }
        Ok(group)
    }

    /// Records what a companion heard, and answers the input its turn answers.
    ///
    /// Words spoken before the companion answered the ones before them are the
    /// same input: the turn answering those stops, and the history keeps one
    /// message with everything the speaker said.
    async fn hear(&mut self, companion: &str, turn: &str, text: &str) -> Result<String> {
        let unanswered = self
            .conversations
            .turns
            .get(companion)
            .filter(|turn| !turn.answered && matches!(turn.dialogue.cause, Cause::Spoken { .. }))
            .map(|turn| Arc::clone(&turn.dialogue))
            .filter(|before| !before.cancel.is_cancelled());
        if let Some(before) = unanswered {
            self.cancel_turn(companion).await;
            let said = format!("{}\n{text}", before.input);
            let message = new_message(turn, Role::User, said.clone());
            let mut db = self.db.acquire().await?;
            let rewritten =
                journal::rewrite_last(&mut db, companion, &before.turn, &message).await?;
            // Without a place, the history has gone on since: the new words are
            // a message of their own.
            if let Some(position) = rewritten {
                self.publish(companion, &[Entry { position, message }]);
                return Ok(said);
            }
        }
        self.append_message(companion, new_message(turn, Role::User, text.into()), None)
            .await?;
        Ok(text.into())
    }

    /// Whether `dialogue` is still its companion's current turn. A cancelled
    /// one is not: at shutdown tokens are cancelled while the map still holds
    /// the turn, and a stopped turn must not take its message back.
    fn is_current_turn(&self, dialogue: &Arc<Dialogue>) -> bool {
        !dialogue.cancel.is_cancelled()
            && self
                .conversations
                .turns
                .get(&dialogue.companion)
                .is_some_and(|turn| Arc::ptr_eq(&turn.dialogue, dialogue))
    }

    /// Takes an utterance away from every other companion that heard it.
    ///
    /// Several companions may hear one spoken utterance, each in a turn with
    /// the same id; the first that shows, says or does something keeps it, and
    /// the others are cancelled. A turn that is no longer its companion's
    /// current one claims nothing.
    pub(crate) async fn claim(&mut self, dialogue: &Arc<Dialogue>) -> bool {
        if !self.is_current_turn(dialogue) {
            return false;
        }
        let others: Vec<String> = self
            .conversations
            .turns
            .iter()
            .filter(|(companion, turn)| {
                turn.dialogue.turn == dialogue.turn && companion.as_str() != dialogue.companion
            })
            .map(|(companion, _)| companion.clone())
            .collect();
        for companion in others {
            self.cancel_turn(&companion).await;
        }
        if let Some(turn) = self.conversations.turns.get_mut(&dialogue.companion) {
            turn.answered = true;
        }
        true
    }

    /// Starts the turn that answers one inbox entry. Its id is the entry's, so
    /// every attempt answers the same entry; a scheduled request is the only
    /// event whose turn may act on the companion's own behalf.
    pub(crate) async fn answer_event(
        &mut self,
        companion_id: &str,
        turn: String,
        event: &Event,
    ) -> Result<()> {
        self.companion(companion_id).await?;
        let cause = match event {
            Event::ScheduleDue { .. } => Cause::Schedule,
            _ => Cause::Event,
        };
        let dialogue = self.dialogue(companion_id, turn, event.prompt(), cause);
        turn::start(self, dialogue, None).await;
        Ok(())
    }

    pub(crate) async fn cancel_turn(&mut self, companion: &str) {
        self.conversations.reacting.remove(companion);
        if let Some(turn) = self.conversations.turns.remove(companion) {
            turn.dialogue.cancel.cancel();
            self.end_approvals(&turn.dialogue).await;
            self.turn_state(&turn.dialogue, w::Outcome::Stopped, None);
        }
    }

    /// Ends what a person allowed for a turn that is over, and the cards it left.
    async fn end_approvals(&mut self, dialogue: &Dialogue) {
        let scope = Scope::Turn(dialogue.turn.clone());
        if self.approvals.end(&dialogue.companion, &scope)
            && let Err(error) = self.announce_snapshot().await
        {
            tracing::warn!(%error, "could not publish the updated approval list");
        }
    }

    /// Publishes that a turn runs, or how it ended and what a failed one tells.
    fn turn_state(
        &mut self,
        dialogue: &Dialogue,
        outcome: w::Outcome,
        failure: Option<w::TurnFailure>,
    ) {
        self.emit(Payload::Turn(Box::new(w::TurnState {
            companion_id: dialogue.companion.clone(),
            turn_id: dialogue.turn.clone(),
            outcome: outcome.into(),
            failure: failure.into(),
            ..Default::default()
        })));
    }

    /// Shows one change to the reply a turn is writing, which its caller has just
    /// found to be current. What follows a cleared reply is read as the next thing
    /// said.
    pub(crate) fn show(&mut self, dialogue: &Dialogue, change: Change) {
        if let Some(turn) = self.conversations.turns.get_mut(&dialogue.companion) {
            match &change {
                Change::Text(text) => turn.partial_text.push_str(text),
                Change::Cleared(_) => turn.partial_text.clear(),
            }
        }
        self.emit(Payload::Delta(Box::new(w::TextDelta {
            companion_id: dialogue.companion.clone(),
            turn_id: dialogue.turn.clone(),
            change: Some(change),
            ..Default::default()
        })));
    }

    pub(crate) fn active_turns(&self) -> Vec<w::ActiveTurn> {
        self.conversations
            .turns
            .iter()
            .filter(|(_, turn)| !turn.dialogue.cancel.is_cancelled())
            .map(|(companion_id, turn)| w::ActiveTurn {
                companion_id: companion_id.clone(),
                turn_id: turn.dialogue.turn.clone(),
                partial_text: turn.partial_text.clone(),
                ..Default::default()
            })
            .collect()
    }

    /// Appends one message of a turn and publishes it, with what the turn answers
    /// before it when nothing of the turn is in the history yet.
    pub(crate) async fn append_turn(
        &mut self,
        dialogue: &Dialogue,
        message: Message,
    ) -> Result<()> {
        let companion = &dialogue.companion;
        let mut db = self.db.acquire().await?;
        let entries = journal::append_turn(&mut db, companion, dialogue.trigger(), message).await?;
        self.publish(companion, &entries);
        Ok(())
    }

    /// Appends one message and publishes it; a tool call is appended the same
    /// way and publishes nothing, since only the prompt history replays one.
    pub(crate) async fn append_message(
        &mut self,
        companion: &str,
        message: Message,
        client_id: Option<String>,
    ) -> Result<()> {
        if message.role == Role::User {
            let talked = &mut self.conversations.talked;
            talked.insert(companion.to_owned(), Instant::now());
        }
        let position = journal::append(
            &mut *self.db.acquire().await?,
            companion,
            &message,
            client_id.as_deref(),
        )
        .await?;
        self.publish(companion, &[Entry { position, message }]);
        Ok(())
    }

    /// Publishes what a commit appended, as a client reads it: the words, and
    /// never the tool calls that only the prompt history replays.
    fn publish(&self, companion: &str, entries: &[Entry]) {
        for entry in entries {
            if let Some(wire) = wire_message(companion, &entry.message, entry.position) {
                self.emit(Payload::Message(Box::new(wire)));
            }
        }
    }

    /// One page of a companion's history, newest last.
    pub(crate) async fn history(&self, request: w::HistoryRequest) -> Result<w::History> {
        self.companion(&request.companion_id).await?;
        let before = (request.before > 0).then_some(request.before);
        let entries = journal::page(
            &mut *self.db.acquire().await?,
            &request.companion_id,
            before,
            request.limit.clamp(1, 200),
        )
        .await?;
        // A place counts from one, so a page that holds the first message has
        // no older one to ask for.
        let next_before = entries
            .first()
            .filter(|entry| entry.position > 1)
            .map_or(0, |entry| entry.position);
        Ok(w::History {
            messages: entries
                .iter()
                .filter_map(|entry| {
                    wire_message(&request.companion_id, &entry.message, entry.position)
                })
                .collect(),
            next_before,
            ..Default::default()
        })
    }
}

/// A new message of `turn`, written now.
fn new_message(turn: &str, role: Role, text: String) -> Message {
    Message {
        id: id(),
        turn_id: turn.to_owned(),
        role,
        text,
        time: now(),
    }
}

/// The message a client reads, or `None` for what only the prompt history
/// keeps: the tool calls the turns made.
fn wire_message(companion: &str, message: &Message, position: u64) -> Option<w::Message> {
    let role = match message.role {
        Role::User => w::message::Role::User,
        Role::Assistant => w::message::Role::Assistant,
        Role::Trigger => w::message::Role::Trigger,
        Role::Action => return None,
    };
    Some(w::Message {
        id: message.id.clone(),
        turn_id: message.turn_id.clone(),
        role: role.into(),
        companion_id: companion.into(),
        text: message.text.clone(),
        created_at: message.time,
        position,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, heard};

    #[test]
    fn dialogue_input_limit_counts_utf16_units() {
        for (unit, limit) in [("a", 32000), ("あ", 32000), ("🙂", 16000)] {
            assert!(Actor::validate_input(&unit.repeat(limit)).is_ok());
            assert!(Actor::validate_input(&unit.repeat(limit + 1)).is_err());
        }
        assert!(Actor::validate_input("  \n ").is_err());
    }

    /// Several companions hear one spoken utterance, each in a turn of the same
    /// id; the first that shows, says or does something keeps it and the others
    /// are gone, so nothing has to remember a winner.
    #[tokio::test]
    async fn the_first_companion_to_answer_an_utterance_silences_the_others() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let cause = Cause::Spoken { alone: false };
        let first = heard(actor, "first", "utterance", cause, "hello");
        let second = heard(actor, "second", "utterance", cause, "hello");
        assert!(actor.claim(&first).await, "the first keeps the utterance");
        assert!(
            second.cancel.is_cancelled(),
            "the other companion is silenced"
        );
        assert!(!actor.conversations.turns.contains_key("second"));
        assert!(
            !actor.claim(&second).await,
            "a silenced turn claims nothing"
        );
        assert!(
            actor.conversations.turns["first"].answered,
            "the winner has answered"
        );
        Ok(())
    }
}
