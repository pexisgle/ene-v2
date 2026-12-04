mod capabilities;
mod dialogue;
mod reflection;
mod tools;
mod turn;

use tools::{dialogue_tools, execute_tool};

use crate::{
    actor::{Actor, Host, Turn, id, now},
    error::{invalid, missing},
    memory::{ReflectionProgress, reflection_memories},
    model::truncate,
    store,
};
use anyhow::Result;
use ene_core::mind::{Message, Prompt, Receipt, Record, Role};
use ene_rpc::{self as w, event::Payload, model_selection};
use rig_core::{
    completion::ToolDefinition,
    message::{ToolCall, ToolName},
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) struct Dialogue {
    pub companion: String,
    pub turn: String,
    pub direct: Option<String>,
    pub cancel: CancellationToken,
    trigger: Trigger,
    deferred: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl Dialogue {
    /// A user turn whose direct message is `direct`.
    pub(crate) fn typed(companion: &str, direct: &str) -> Self {
        Self {
            companion: companion.into(),
            turn: "turn".into(),
            direct: Some(direct.into()),
            cancel: CancellationToken::new(),
            trigger: Trigger::User,
            deferred: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

struct Conversation {
    system: String,
    summary: String,
    history: Vec<Message>,
    state: w::Mind,
    observation: Option<(String, String)>,
    notices: Vec<String>,
    input: String,
    memories: Vec<w::Memory>,
}

impl Actor {
    pub(crate) async fn send(&mut self, request: w::SendRequest) -> Result<w::Receipt> {
        let mutation = store::key(request.mutation.as_option())?;
        let companion = self.companion(&request.companion_id).await?;
        let hash = store::fingerprint(&("chat", &request))?;
        Self::validate_input(&request.text)?;
        if let Some(id) = self
            .journal(&companion.id)
            .await?
            .receipt(&mutation.request_key, &hash)
            .await?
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
            Some(Receipt {
                key: mutation.request_key.clone(),
                fingerprint: hash,
            }),
        )
        .await?;
        dialogue::start_dialogue(self, companion, turn.clone(), request.text, Trigger::User)
            .await?;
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

    pub(crate) async fn trigger(&mut self, companion_id: &str, text: String) -> Result<()> {
        let companion = self.companion(companion_id).await?;
        dialogue::start_dialogue(self, companion, id(), text, Trigger::Event).await
    }

    pub(crate) async fn send_group(
        &mut self,
        companions: Vec<w::Companion>,
        text: String,
        key: &str,
    ) -> Result<w::Receipt> {
        let hash = store::fingerprint(&("voice", &text))?;
        let mut db = self.db.acquire().await?;
        if let Some(saved) = store::replay(&mut db, key, &hash).await? {
            return Ok(saved);
        }
        let group = id();
        let response = w::Receipt {
            id: group.clone(),
            ..Default::default()
        };
        store::acknowledge(&mut db, key, &hash, &response).await?;
        drop(db);
        self.conversations.groups.insert(group.clone(), None);
        if Self::validate_input(&text).is_ok() {
            for companion in companions {
                let message = Message {
                    id: id(),
                    turn_id: group.clone(),
                    role: Role::User,
                    text: text.clone(),
                    time: now(),
                };
                self.append_message(&companion.id, message, None).await?;
                dialogue::start_dialogue(
                    self,
                    companion,
                    group.clone(),
                    text.clone(),
                    Trigger::Group,
                )
                .await?;
            }
        }
        self.conversations.clean_group(&group);
        Ok(response)
    }

    /// Whether `dialogue` is still its companion's current turn.
    fn is_current_turn(&self, dialogue: &Dialogue) -> bool {
        self.conversations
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

    pub(crate) async fn schedule_event(
        &mut self,
        companion_id: &str,
        turn_id: String,
        text: String,
    ) -> Result<()> {
        let companion = self.companion(companion_id).await?;
        dialogue::start_dialogue(self, companion, turn_id, text, Trigger::Schedule).await
    }

    pub(crate) async fn stop_chat(&mut self, request: w::StopRequest) -> Result<w::Empty> {
        let mutation = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("stop_chat", &request))?;
        let mut tx = self.db.begin().await?;
        if let Some(replayed) = store::replay(&mut tx, &mutation.request_key, &hash).await? {
            return Ok(replayed);
        }
        self.cancel_turn(&request.id).await;
        crate::voice::stop_speech(self, &request.id);
        let reply = w::Empty::default();
        store::acknowledge(&mut tx, &mutation.request_key, &hash, &reply).await?;
        tx.commit().await?;
        Ok(reply)
    }

    pub(crate) async fn cancel_turn(&mut self, companion: &str) {
        crate::character::reactions::cancel_character_event(self, companion);
        if let Some(turn) = self.conversations.turns.remove(companion) {
            turn.cancel.cancel();
            self.conversations.clean_group(&turn.id);
            let revoked = self.approvals.revoke(companion, &turn.id);
            self.turn_state(companion.to_owned(), turn.id, w::Outcome::Stopped);
            if revoked != 0 && self.announce_snapshot().await.is_err() {
                tracing::warn!("could not publish the updated approval list");
            }
        }
    }

    fn turn_state(&mut self, companion_id: String, turn_id: String, outcome: w::Outcome) {
        self.emit(Payload::Turn(Box::new(w::TurnState {
            companion_id,
            turn_id,
            outcome: outcome.into(),
            ..Default::default()
        })));
    }

    pub(crate) fn emit_delta(&mut self, delta: w::TextDelta) {
        let Some(turn) = self.conversations.turns.get_mut(&delta.companion_id) else {
            return;
        };
        if turn.id != delta.turn_id {
            return;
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
        receipt: Option<Receipt>,
    ) -> Result<()> {
        let journal = self.journal(companion).await?;
        let wire = wire_message(companion, &message, journal.len());
        journal.append(Record::Entry { message, receipt }).await?;
        self.emit(Payload::Message(Box::new(wire)));
        Ok(())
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
            .map(|(offset, message)| wire_message(&request.companion_id, message, start + offset))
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
        let conversation = journal.reflection_messages(reflection_budget).await?;
        if conversation.is_empty() {
            return Ok(());
        }
        let start = journal.unsummarized_start() as u64;
        let through = start + conversation.len() as u64;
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

fn wire_message(companion: &str, message: &Message, index: usize) -> w::Message {
    let role = match message.role {
        Role::User => w::message::Role::User,
        Role::Assistant => w::message::Role::Assistant,
        Role::Trigger => w::message::Role::Trigger,
    };
    w::Message {
        id: message.id.clone(),
        turn_id: message.turn_id.clone(),
        role: role.into(),
        companion_id: companion.into(),
        text: message.text.clone(),
        created_at: message.time,
        position: (index + 1) as u64,
        ..Default::default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    User,
    Group,
    Event,
    Schedule,
}

pub(crate) fn mutation() -> buffa::MessageField<w::Mutation, buffa::Inline<w::Mutation>> {
    Some(w::Mutation {
        request_key: id(),
        ..Default::default()
    })
    .into()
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
