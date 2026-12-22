mod dialogue;
mod reflection;
mod tools;
mod turn;

pub(crate) use turn::{Draft, start_draft};

use crate::voice::latency::TurnTrace;
use std::sync::Arc;

pub(crate) use tools::check_tool;
use tools::{dialogue_tools, execute_tool};

use crate::{
    actor::{Actor, Host, Turn, id, now},
    error::invalid,
    memory::{ReflectionProgress, reflection_memories},
    model::{Ask, truncate},
};
use anyhow::Result;
use ene_core::mind::{Action, Message, Prompt, Record, Role};
use ene_rpc::{self as w, event::Payload, model_selection};
use rig_core::message::ToolCall;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) struct Dialogue {
    pub companion: String,
    pub turn: String,
    /// What this turn answers: the person's words, or the host event that
    /// started it, which its journal keeps as the turn's trigger.
    pub input: String,
    pub cancel: CancellationToken,
    trigger: Trigger,
    deferred: std::sync::atomic::AtomicBool,
    /// How the speech model wants the reply written; its markup never reaches
    /// what the listener reads or the history.
    guide: ene_core::speech_guide::SpeechGuide,
}

impl Dialogue {
    /// The person's own words, when the turn answers them: a host event is no
    /// dialogue of theirs.
    pub(crate) fn direct(&self) -> Option<&str> {
        matches!(self.trigger, Trigger::User | Trigger::Group).then_some(&self.input)
    }
}

#[derive(Clone)]
struct Conversation {
    system: String,
    summary: String,
    history: Vec<Message>,
    state: w::Mind,
    observation: Option<(String, String)>,
    notices: Vec<String>,
    input: String,
    memories: Vec<w::Memory>,
    /// The quick reply this turn already spoke, which the head answers after
    /// the latest input rather than in the history.
    quick_reply: Option<String>,
}

impl Actor {
    pub(crate) async fn send(&mut self, request: w::SendRequest) -> Result<w::Receipt> {
        let companion = self.companion(&request.companion_id).await?;
        Self::validate_input(&request.text)?;
        if request.message_id.len() > 128 {
            return Err(crate::error::invalid("message id too long"));
        }
        let client_id = Some(request.message_id.clone()).filter(|id| !id.is_empty());
        if let Some(client_id) = &client_id
            && let Some(id) = self.journal(&companion.id).await?.sent(client_id).await?
        {
            return Ok(w::Receipt {
                id,
                ..Default::default()
            });
        }
        let turn = id();
        self.append_message(
            &companion.id,
            Message {
                id: turn.clone(),
                turn_id: turn.clone(),
                role: Role::User,
                text: request.text.clone(),
                time: now(),
            },
            client_id,
        )
        .await?;
        crate::approval::answer_in_conversation(self, &companion.id, &request.text).await?;
        // A typed message interrupts the voice at once, with no backchannel check.
        crate::voice::stop_speech(self, &companion.id);
        let companion_id = companion.id.clone();
        let started = dialogue::start_dialogue(
            self,
            companion,
            dialogue::TurnStart {
                turn: turn.clone(),
                input: request.text,
                trigger: Trigger::User,
                ..Default::default()
            },
        )
        .await;
        if let Err(error) = started {
            // The turn never began, so nothing of it was journalled after the
            // message: it goes back to the person instead of staying twice.
            let retracted = self
                .retract_failed(&companion_id, &turn, Trigger::User)
                .await;
            self.turn_state(companion_id, turn, w::Outcome::Failed, retracted);
            return Err(error);
        }
        Ok(w::Receipt {
            id: turn,
            ..Default::default()
        })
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
        let companion = self.companion(companion_id).await?;
        dialogue::start_dialogue(
            self,
            companion,
            dialogue::TurnStart {
                turn: id(),
                input: text,
                trigger: Trigger::Event,
                ..Default::default()
            },
        )
        .await?;
        Ok(self.conversations.turns.contains_key(companion_id))
    }

    /// Starts a grouped utterance, carrying the timings of the spoken turn
    /// that produced it and, when one is running, its draft.
    ///
    /// The trace and the draft reach the turn a companion claims, so a draft
    /// never answers for a companion it was not made for.
    pub(crate) async fn send_group(
        &mut self,
        companions: Vec<w::Companion>,
        text: String,
        trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
        mut draft: Option<Draft>,
    ) -> Result<w::Receipt> {
        let group = id();
        let response = w::Receipt {
            id: group.clone(),
            ..Default::default()
        };
        self.conversations.groups.insert(group.clone(), None);
        // One companion hears this spoken turn alone, so it is told how to
        // answer a backchannel rather than how to stay quiet for a group.
        let single_voice = companions.len() == 1;
        if Self::validate_input(&text).is_ok() {
            for companion in companions {
                let mut message = Message {
                    id: id(),
                    turn_id: group.clone(),
                    role: Role::User,
                    text: text.clone(),
                    time: now(),
                };
                self.continue_input(&companion.id, &mut message).await?;
                crate::approval::answer_in_conversation(self, &companion.id, &text).await?;
                let unanswered = (companion.id.clone(), (group.clone(), message.text.clone()));
                dialogue::start_dialogue(
                    self,
                    companion,
                    dialogue::TurnStart {
                        turn: group.clone(),
                        input: message.text,
                        trigger: Trigger::Group,
                        single_voice,
                        trace: trace.clone(),
                        draft: draft.take(),
                    },
                )
                .await?;
                // Until the turn shows, says or does something, what the
                // speaker goes on to say is still this input.
                self.conversations.unanswered.extend([unanswered]);
            }
        }
        self.conversations.clean_group(&group);
        Ok(response)
    }

    /// Records a spoken input, folded into the one before it when the
    /// companion has not answered that yet: the turn answering it stops, and
    /// the history keeps one user message with everything the speaker said.
    async fn continue_input(&mut self, companion: &str, message: &mut Message) -> Result<()> {
        let unanswered = self
            .conversations
            .unanswered
            .remove(companion)
            .filter(|(turn, _)| {
                self.conversations
                    .turns
                    .get(companion)
                    .is_some_and(|current| current.id == *turn && !current.cancel.is_cancelled())
            });
        let Some((turn, said)) = unanswered else {
            return self.append_message(companion, message.clone(), None).await;
        };
        self.cancel_turn(companion).await;
        message.text = format!("{said}\n{}", message.text);
        let journal = self.journal(companion).await?;
        if !journal.rewrite_last(&turn, message).await? {
            return self.append_message(companion, message.clone(), None).await;
        }
        let wire = wire_message(companion, message, journal.len() - 1);
        if let Some(wire) = wire {
            self.emit(Payload::Message(Box::new(wire)));
        }
        Ok(())
    }

    /// Whether `dialogue` is still its companion's current turn. A cancelled
    /// one is not: an inbox entry's id is its turn's id again on the next
    /// attempt.
    fn is_current_turn(&self, dialogue: &Dialogue) -> bool {
        !dialogue.cancel.is_cancelled()
            && self
                .conversations
                .turns
                .get(&dialogue.companion)
                .is_some_and(|turn| turn.id == dialogue.turn)
    }

    pub(crate) async fn claim(&mut self, dialogue: &Dialogue) -> bool {
        if dialogue.trigger != Trigger::Group {
            return true;
        }
        let Some(winner) = self.conversations.groups.get_mut(&dialogue.turn) else {
            return false;
        };
        if let Some(owner) = winner {
            return *owner == dialogue.companion;
        }
        *winner = Some(dialogue.companion.clone());
        let others: Vec<_> = self
            .conversations
            .turns
            .iter()
            .filter(|(companion, turn)| {
                turn.id == dialogue.turn && **companion != dialogue.companion
            })
            .map(|(companion, _)| companion.clone())
            .collect();
        for companion in others {
            self.cancel_turn(&companion).await;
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
        event: &ene_core::event::Event,
    ) -> Result<()> {
        let companion = self.companion(companion_id).await?;
        let trigger = match event {
            ene_core::event::Event::ScheduleDue { .. } => Trigger::Schedule,
            _ => Trigger::Event,
        };
        dialogue::start_dialogue(
            self,
            companion,
            dialogue::TurnStart {
                turn,
                input: event.prompt(),
                trigger,
                ..Default::default()
            },
        )
        .await
    }

    pub(crate) async fn cancel_turn(&mut self, companion: &str) {
        crate::character::reactions::cancel_character_event(self, companion);
        if let Some(turn) = self.conversations.turns.remove(companion) {
            turn.cancel.cancel();
            self.conversations.clean_group(&turn.id);
            let revoked = self.approvals.revoke(companion, &turn.id);
            self.turn_state(companion.to_owned(), turn.id, w::Outcome::Stopped, None);
            if revoked != 0 && self.announce_snapshot().await.is_err() {
                tracing::warn!("could not publish the updated approval list");
            }
        }
    }

    fn turn_state(
        &mut self,
        companion_id: String,
        turn_id: String,
        outcome: w::Outcome,
        retracted: Option<String>,
    ) {
        self.emit(Payload::Turn(Box::new(w::TurnState {
            companion_id,
            turn_id,
            outcome: outcome.into(),
            retracted_text: retracted,
            ..Default::default()
        })));
    }

    /// Takes back the words of a typed message whose turn failed before
    /// anything answered it, so the person's text is not sent twice.
    ///
    /// The journal decides what is still the turn's: a reply, a tool call or a
    /// newer message after it keeps it. A turn the person did not start, and a
    /// cancelled one, keeps its message too.
    async fn retract_failed(
        &mut self,
        companion: &str,
        turn: &str,
        trigger: Trigger,
    ) -> Option<String> {
        if trigger != Trigger::User {
            return None;
        }
        let retracted = match self.journal(companion).await {
            Ok(journal) => journal.retract(turn).await,
            Err(error) => Err(error),
        };
        match retracted {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(%error, "the failed message could not be taken back");
                None
            }
        }
    }

    pub(crate) fn emit_delta(&mut self, delta: w::TextDelta) {
        let Some(turn) = self.conversations.turns.get_mut(&delta.companion_id) else {
            return;
        };
        if turn.id != delta.turn_id {
            return;
        }
        if !delta.text.is_empty() {
            self.conversations.unanswered.remove(&delta.companion_id);
        }
        if delta.reset {
            turn.partial_text.clear();
        } else {
            turn.partial_text.push_str(&delta.text);
        }
        self.emit(Payload::Delta(Box::new(delta)));
    }

    pub(crate) fn active_turns(&self) -> Vec<w::ActiveTurn> {
        self.conversations
            .turns
            .iter()
            .filter(|(_, turn)| !turn.cancel.is_cancelled())
            .map(|(companion_id, turn)| w::ActiveTurn {
                companion_id: companion_id.clone(),
                turn_id: turn.id.clone(),
                partial_text: turn.partial_text.clone(),
                ..Default::default()
            })
            .collect()
    }

    pub(crate) async fn append_message(
        &mut self,
        companion: &str,
        message: Message,
        client_id: Option<String>,
    ) -> Result<()> {
        if message.role == Role::User {
            self.talked
                .insert(companion.to_owned(), tokio::time::Instant::now());
        }
        let journal = self.journal(companion).await?;
        let wire = wire_message(companion, &message, journal.len());
        journal.append(Record::Entry { message, client_id }).await?;
        if let Some(wire) = wire {
            self.emit(Payload::Message(Box::new(wire)));
        }
        Ok(())
    }

    /// Journals a tool call the turn made, which only the prompt history
    /// replays: a client reads what the companion said, not what it called.
    pub(crate) async fn append_action(&mut self, companion: &str, message: Message) -> Result<()> {
        self.journal(companion)
            .await?
            .append(Record::Entry {
                message,
                client_id: None,
            })
            .await
    }

    pub(crate) async fn history(&mut self, request: w::HistoryRequest) -> Result<w::History> {
        self.companion(&request.companion_id).await?;
        let journal = self.journal(&request.companion_id).await?;
        let end = if request.before == 0 {
            journal.len()
        } else {
            usize::try_from(request.before.saturating_sub(1))
                .unwrap_or(usize::MAX)
                .min(journal.len())
        };
        let start = end.saturating_sub(request.limit.clamp(1, 200) as usize);
        let messages = journal
            .messages(start..end)
            .await?
            .iter()
            .enumerate()
            .filter_map(|(offset, message)| {
                wire_message(&request.companion_id, message, start + offset)
            })
            .collect();
        Ok(w::History {
            messages,
            next_before: if start == 0 { 0 } else { (start + 1) as u64 },
            ..Default::default()
        })
    }

    async fn maybe_reflect(
        &mut self,
        companion_id: &str,
        usage: crate::model::TurnUsage,
    ) -> Result<()> {
        if self.conversations.reflecting.contains_key(companion_id)
            || usage.tokens < usage.budget.saturating_mul(2) / 3
        {
            return Ok(());
        }
        let companion = self.companion(companion_id).await?;
        let Ok((selection, connection)) = self
            .selection(&companion, model_selection::Role::Reflection)
            .await
        else {
            return Ok(());
        };
        let context = self.models.catalog.context(&connection, &selection.model);
        let capacity = context.unwrap_or(16_000);
        let mind = crate::memory::mind(self, companion_id).await?;
        let journal = self.journal(companion_id).await?;
        let reflection_budget = (capacity as usize).saturating_sub(6000).max(1000);
        let (conversation, through) = journal.reflection_messages(reflection_budget).await?;
        if conversation.is_empty() {
            return Ok(());
        }
        let start = journal.unsummarized_start() as u64;
        let through = through as u64;
        let provenance = format!("conversation:{}:{}", start + 1, through);
        let visible = journal.injected_for(&conversation).await?;
        let previous_summary = journal.summary.as_ref().map(|summary| summary.text.clone());
        let snippet = reflection::reflection_snippet(&conversation);
        let existing = reflection_memories(self, companion_id, &snippet).await?;
        let existing_revisions = existing
            .iter()
            .map(|memory| (memory.id.clone(), memory.revision))
            .collect();
        let existing: Vec<_> = existing
            .iter()
            .map(|memory| {
                json!({
                    "id": &memory.id,
                    "revision": memory.revision,
                    "importance": memory.importance,
                    "text": &memory.text,
                    "forgotten": memory.importance <= 1,
                })
            })
            .collect();
        let input = json!({
            "previous_summary": previous_summary,
            "mind": mind,
            "injected_memory_ids": visible.keys().collect::<Vec<_>>(),
            "existing_memories": existing,
        });
        let batches = ene_core::mind::reflection_batches(conversation, reflection_budget);
        let mind_revision = mind.revision;
        let models = self.models.clone();
        let host = self.host.clone();
        let companion = companion_id.to_owned();
        self.conversations
            .reflecting
            .insert(companion.clone(), through);
        self.jobs.spawn(async move {
            let result = tokio::select! {
                () = host.shutdown.cancelled() => return,
                outcome = reflection::reflect(models.model(selection, connection), input, batches) => outcome,
            };
            let _closed = host
                .call(move |actor| {
                    Box::pin(async move {
                        if actor.conversations.reflecting.remove(&companion) == Some(through)
                            && let Ok(reflection) = result
                        {
                            crate::memory::commit_reflection(actor, &companion,
                                    ReflectionProgress {
                                        through,
                                        mind_revision,
                                        reflection,
                                        visible,
                                        existing_revisions,
                                        provenance,
                                    },
                                )
                                .await?;
                        }
                        Ok(())
                    })
                })
                .await;
        });
        Ok(())
    }
}

/// The message a client reads, or `None` for what only the prompt history
/// keeps: the tool calls the turns made.
fn wire_message(companion: &str, message: &Message, index: usize) -> Option<w::Message> {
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
        position: (index + 1) as u64,
        ..Default::default()
    })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Trigger {
    #[default]
    User,
    Group,
    Event,
    Schedule,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dialogue_input_limit_counts_utf16_units() {
        for (unit, limit) in [("a", 32000), ("あ", 32000), ("🙂", 16000)] {
            assert!(Actor::validate_input(&unit.repeat(limit)).is_ok());
            assert!(Actor::validate_input(&unit.repeat(limit + 1)).is_err());
        }
        assert!(Actor::validate_input("  \n ").is_err());
    }
}
