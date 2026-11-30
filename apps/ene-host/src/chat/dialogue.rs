use crate::chat::turn::{TurnRoles, TurnRunner};
use crate::schedule::ScheduleCommands as _;

use super::*;

pub(super) async fn start_dialogue(
    actor: &mut Actor,
    companion: w::Companion,
    turn: String,
    input: String,
    trigger: Trigger,
) -> Result<()> {
    actor.cancel_turn(&companion.id);
    let connection = actor
        .selection(&companion, model_selection::Role::Dialogue)
        .await;
    let (selection, connection) = match connection {
        Ok(value) => value,
        Err(_) if trigger == Trigger::Schedule => return Ok(()),
        Err(_) => {
            actor.emit(Payload::Notice(Box::new(w::Notice {
                companion_id: companion.id.clone(),
                text: "対話モデルを設定してください。".into(),
                ..Default::default()
            })));
            actor.turn_state(companion.id, turn, w::Outcome::Failed);
            return Ok(());
        }
    };
    let mut context = conversation(actor, &companion, &turn, input).await?;
    if trigger == Trigger::Group {
        context.system.push_str("\n音声は他のコンパニオンにも届いています。自分宛てか、話題と自分の人格から判断してください。自分宛てでなければツールを使わず <silent/> とだけ答えてください。");
    }
    let embedding = actor
        .selection(&companion, model_selection::Role::Embedding)
        .await
        .ok();
    let db = actor.db.clone();
    let cancel = actor.host.shutdown.child_token();
    actor.turns.insert(
        companion.id.clone(),
        Turn {
            id: turn.clone(),
            cancel: cancel.clone(),
        },
    );
    actor.turn_state(companion.id.clone(), turn.clone(), w::Outcome::Running);
    let runner = TurnRunner {
        host: actor.host.clone(),
        models: actor.models.clone(),
        db,
        roles: TurnRoles {
            dialogue: (selection, connection),
            embedding,
        },
    };
    let dialogue = std::sync::Arc::new(Dialogue {
        companion: companion.id,
        turn,
        direct: matches!(trigger, Trigger::User | Trigger::Group).then(|| context.input.clone()),
        cancel,
        grouped: trigger == Trigger::Group,
        scheduled: trigger == Trigger::Schedule,
        deferred: Default::default(),
    });
    actor.jobs.spawn(async move {
        let (dialogue, memories, result) = runner.run(dialogue, trigger, context).await;
        let _closed = runner
            .host
            .call(move |actor| {
                Box::pin(async move { finish_dialogue(actor, &dialogue, memories, result).await })
            })
            .await;
    });
    Ok(())
}

async fn conversation(
    actor: &mut Actor,
    companion: &w::Companion,
    turn: &str,
    input: String,
) -> Result<Conversation> {
    let character = {
        let mut db = actor.db.acquire().await?;
        store::get::<w::Character>(&mut db, "character", &companion.character_id)
            .await?
            .ok_or_else(|| missing("character not found"))?
    };
    let mut mind = actor.mind(&companion.id).await?;
    if now().saturating_sub(mind.observed_at) >= 21600 {
        mind.emotion.clear();
    }
    let memories = actor.recall(&companion.id, &input).await?;
    let observation = actor
        .observations
        .get(&companion.id)
        .and_then(|current| current.value.clone());
    let notices = actor.notices.remove(&companion.id).unwrap_or_default();
    let dynamic = dynamic(&mind, &memories, observation.as_ref(), &notices)?;
    actor.restore_summary(&companion.id).await?;
    let journal = actor.journal(&companion.id).await?;
    let summary = journal
        .summary
        .as_ref()
        .map_or("", |summary| summary.text.as_str());
    let start = journal
        .summary
        .as_ref()
        .map_or(0, |summary| summary.through as usize);
    let history = &journal.entries[start..];
    let history = if history.last().is_some_and(|last| last.turn_id == turn) {
        &history[..history.len() - 1]
    } else {
        history
    };
    Ok(Conversation {
        system: format!(
            "{SYSTEM}\nコンパニオン名: {}\n人格設定: {}",
            companion.name,
            crate::character::profile_prompt(&character.profile)
        ),
        summary: summary.into(),
        history: history.to_vec(),
        dynamic,
        state: mind,
        observation,
        notices,
        input,
        memories,
    })
}

async fn finish_dialogue(
    actor: &mut Actor,
    dialogue: &Dialogue,
    memories: Vec<w::Memory>,
    result: Result<(String, bool, crate::model::TurnUsage)>,
) -> Result<()> {
    if dialogue.cancel.is_cancelled()
        || !actor
            .turns
            .get(&dialogue.companion)
            .is_some_and(|turn| turn.id == dialogue.turn)
    {
        return Ok(());
    }
    let (result, usage) = match result {
        Ok((text, streamed, usage)) => (
            persist_dialogue(actor, dialogue, memories, text, streamed).await,
            Some(usage),
        ),
        Err(error) => (Err(error), None),
    };
    let outcome = match result {
        Ok(()) => w::Outcome::Completed,
        Err(error) => {
            let message = error
                .downcast_ref::<crate::error::ApiError>()
                .map_or("応答を生成できませんでした。", |error| {
                    error.1
                });
            actor.emit(Payload::Notice(Box::new(w::Notice {
                companion_id: dialogue.companion.clone(),
                text: message.into(),
                ..Default::default()
            })));
            w::Outcome::Failed
        }
    };
    actor.turns.remove(&dialogue.companion);
    actor.clean_group(&dialogue.turn);
    actor.turn_state(dialogue.companion.clone(), dialogue.turn.clone(), outcome);
    if outcome == w::Outcome::Completed
        && let Some(usage) = usage
    {
        actor.maybe_reflect(&dialogue.companion, usage).await?;
    }
    Ok(())
}
async fn persist_dialogue(
    actor: &mut Actor,
    dialogue: &Dialogue,
    memories: Vec<w::Memory>,
    text: String,
    streamed: bool,
) -> Result<()> {
    record_injection(actor, dialogue, memories).await?;
    let reply = !text.trim().is_empty() && text.trim() != "<silent/>" && actor.claim(dialogue);
    if reply {
        append_reply(actor, dialogue, &text).await?;
        notify_character(actor, &dialogue.companion, &text).await;
    }
    if dialogue.scheduled {
        actor.complete_schedule(&dialogue.turn).await?;
    }
    if reply && !streamed {
        actor.speak_if_configured(&dialogue.companion, text).await?;
    }
    Ok(())
}

/// Journals the memories the prompt injected, so a later turn can tell what
/// the reply actually saw.
async fn record_injection(
    actor: &mut Actor,
    dialogue: &Dialogue,
    memories: Vec<w::Memory>,
) -> Result<()> {
    if memories.is_empty() {
        return Ok(());
    }
    actor
        .journal(&dialogue.companion)
        .await?
        .append(Record::Injection {
            turn_id: dialogue.turn.clone(),
            memories: memories
                .into_iter()
                .map(|memory| (memory.id, memory.revision))
                .collect(),
        })
        .await
}

/// Appends a reply to the journal, opening it with the host's trigger
/// message when the turn came from a notice rather than the user.
async fn append_reply(actor: &mut Actor, dialogue: &Dialogue, text: &str) -> Result<()> {
    if dialogue.direct.is_none()
        && !trigger_recorded(actor, &dialogue.companion, &dialogue.turn).await?
    {
        actor
            .append_message(
                &dialogue.companion,
                Message {
                    id: id(),
                    turn_id: dialogue.turn.clone(),
                    role: Role::Trigger,
                    text: "ホストからの通知".into(),
                    time: now(),
                },
                None,
            )
            .await?;
    }
    actor
        .append_message(
            &dialogue.companion,
            Message {
                id: id(),
                turn_id: dialogue.turn.clone(),
                role: Role::Assistant,
                text: text.to_owned(),
                time: now(),
            },
            None,
        )
        .await
}

/// Whether this turn already carries the host's trigger message.
async fn trigger_recorded(actor: &mut Actor, companion: &str, turn: &str) -> Result<bool> {
    Ok(actor
        .journal(companion)
        .await?
        .entries
        .iter()
        .any(|message| message.turn_id == turn && message.role == Role::Trigger))
}

/// A host character plugin sees the exchange that just ended, with the text
/// clipped to what its state and its actions may use. A plugin that cannot
/// answer must not fail the turn.
async fn notify_character(actor: &mut Actor, companion: &str, text: &str) {
    if let Err(error) = crate::character::reactions::queue_character_event(
        actor,
        companion,
        ene_plugin::CharacterEvent::ConversationFinished {
            text: crate::model::truncate(text, 512).to_owned(),
        },
    )
    .await
    {
        tracing::debug!(%error, "character dialogue event was not delivered");
    }
}

impl Conversation {
    pub(super) fn prompt(&self) -> Prompt<'_> {
        Prompt {
            system: &self.system,
            summary: &self.summary,
            history: &self.history,
            dynamic: &self.dynamic,
            input: &self.input,
        }
    }
}

pub(super) fn dynamic(
    mind: &w::Mind,
    memories: &[w::Memory],
    observation: Option<&(String, String)>,
    notices: &[String],
) -> Result<String> {
    let mut context = json!({
        "time": jiff::ZonedDateTime::now().to_string(),
        "mind": mind,
        "perception": observation.map(|(fact, interpretation)| json!({"observation": fact, "interpretation": interpretation})),
        "memories": memories.iter().map(|memory| json!({"id": memory.id, "text": truncate(&memory.text, 550)})).collect::<Vec<_>>(),
    });
    if !notices.is_empty() {
        context["notices"] = json!(notices);
    }
    Ok(serde_json::to_string(&context)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_notice_reaches_the_dynamic_context_only_once() -> Result<()> {
        let notices = ["work has stalled".to_owned()];
        let context = dynamic(&w::Mind::default(), &[], None, &notices)?;
        assert!(context.contains("\"notices\":[\"work has stalled\"]"));
        let quiet = dynamic(&w::Mind::default(), &[], None, &[])?;
        assert!(!quiet.contains("notices"));
        Ok(())
    }
}
