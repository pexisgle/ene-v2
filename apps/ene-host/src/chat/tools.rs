use super::*;

pub(super) fn dialogue_tools(trigger: Trigger) -> Result<Vec<ToolDefinition>> {
    if trigger == Trigger::Event {
        return Ok(Vec::new());
    }
    let define = |name, description, properties| {
        Ok::<_, anyhow::Error>(ToolDefinition::new(
            ToolName::new(name)?,
            description,
            json!({"type": "object", "properties": properties, "additionalProperties": false}),
        ))
    };
    let work = define(
        "work",
        "List delegated work, start or update it, or stop a session. Start work for anything that needs a tool you do not have here, such as operating the screen, running commands or a plugin's tools; work has them. Before stop, list the work when you are not sure of its session ID.",
        json!({
            "action": {"enum": ["list", "start", "update", "stop"]},
            "session": {"type": "string"},
            "instruction": {"type": "string"},
        }),
    )?;
    if trigger == Trigger::Schedule {
        return Ok(vec![work]);
    }
    Ok(vec![
        work,
        define(
            "schedule",
            "Create, list or delete once-only and cron schedules",
            json!({
                "action": {"enum": ["create", "list", "delete"]},
                "id": {"type": "string"},
                "instruction": {"type": "string"},
                "at": {"type": "string"},
                "cron": {"type": "string"},
                "zone": {"type": "string"},
            }),
        )?,
        define(
            "memory",
            "Search, remember, correct, forget, share or erase memories",
            json!({
                "action": {"enum": ["search", "remember", "correct", "forget", "share", "erase"]},
                "id": {"type": "string"},
                "text": {"type": "string"},
                "importance": {"type": "integer", "minimum": 0, "maximum": 10},
                "shared": {"type": "boolean"},
            }),
        )?,
        define(
            "skill",
            "List reusable skills, read one, or record a proven procedure",
            json!({
                "action": {"enum": ["list", "get", "save"]},
                "name": {"type": "string"},
                "overview": {"type": "string"},
                "instructions": {"type": "string"},
            }),
        )?,
    ])
}

/// One string argument of a tool call, empty when the model left it out.
fn arg<'a>(input: &'a serde_json::Map<String, Value>, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Runs one call of the turn and journals it as the turn's action, which is the
/// one path every call takes: the head's, the quick reply's, the dialogue tools
/// and the device capabilities.
///
/// The action is journalled whatever the call answers, since the history must
/// show what the turn did; the call's own output, or its failure, is what it
/// answers the model with.
pub(super) async fn execute_tool(
    host: Host,
    dialogue: std::sync::Arc<Dialogue>,
    call: ToolCall,
) -> Result<String> {
    // Boxed so running and journalling a call does not grow every future that
    // awaits one.
    let result = Box::pin(run_tool(&host, &dialogue, &call)).await;
    Box::pin(keep_action(&host, &dialogue, &call, &result)).await;
    result
}

async fn run_tool(
    host: &Host,
    dialogue: &std::sync::Arc<Dialogue>,
    call: &ToolCall,
) -> Result<String> {
    let input = call.function.arguments.clone();
    let name = call.function.name.clone();
    // A turn that acted has answered: what the speaker says next is new.
    let companion = dialogue.companion.clone();
    host.call(move |actor| {
        Box::pin(async move {
            actor.conversations.unanswered.remove(&companion);
            Ok(())
        })
    })
    .await?;
    if name.as_str().starts_with("device_") {
        return super::capabilities::invoke(host, dialogue, name.as_str(), input).await;
    }
    if name.as_str() == "memory" && arg(&input, "action") == "search" {
        host.call({
            let dialogue = dialogue.clone();
            move |actor| Box::pin(async move { check_tool(actor, &dialogue, true).await })
        })
        .await?;
        let memories = host
            .search_memories(
                w::MemoryQuery {
                    companion_id: dialogue.companion.clone(),
                    query: arg(&input, "text").into(),
                    limit: 10,
                    ..Default::default()
                },
                &dialogue.cancel,
            )
            .await?;
        return Ok(serde_json::to_string(&memories)?);
    }
    let dialogue = dialogue.clone();
    host.call(move |actor| Box::pin(async move { dispatch(actor, &dialogue, &name, &input).await }))
        .await
}

/// How much of a call's output the history keeps: the model already read all of
/// it, and the history only has to show what the call did.
const ACTION_OUTPUT_CHARS: usize = 2_000;

/// Journals the call as the turn's action, while the turn is still the
/// companion's current one: a call a superseded turn made belongs to nothing
/// the companion said.
///
/// A journal that refuses the action leaves the turn as it was; the call itself
/// already ran.
async fn keep_action(
    host: &Host,
    dialogue: &std::sync::Arc<Dialogue>,
    call: &ToolCall,
    result: &Result<String>,
) {
    let output = match result {
        Ok(output) => output.clone(),
        Err(error) => crate::error::tool_failure(error),
    };
    let action = Action {
        call: call.id.wire().into_owned(),
        tool: call.function.name.as_str().to_owned(),
        arguments: call.function.arguments.clone(),
        output: truncate(&output, ACTION_OUTPUT_CHARS).to_owned(),
    };
    let Ok(text) = serde_json::to_string(&action) else {
        tracing::debug!("the call could not be written into the history");
        return;
    };
    let message = Message {
        id: id(),
        turn_id: dialogue.turn.clone(),
        role: Role::Action,
        text,
        time: now(),
    };
    let dialogue = dialogue.clone();
    if let Err(error) = host
        .call(move |actor| {
            Box::pin(async move {
                if dialogue.cancel.is_cancelled() || !actor.is_current_turn(&dialogue) {
                    return Ok(());
                }
                actor.append_action(&dialogue.companion, message).await
            })
        })
        .await
    {
        tracing::debug!(%error, "the call was not journalled");
    }
}

pub(super) async fn check_tool(actor: &mut Actor, dialogue: &Dialogue, claim: bool) -> Result<()> {
    if dialogue.cancel.is_cancelled() || !actor.is_current_turn(dialogue) {
        return Err(invalid("dialogue turn is no longer active"));
    }
    if claim && !actor.claim(dialogue).await {
        return Err(invalid("another companion owns this utterance"));
    }
    Ok(())
}

async fn dispatch(
    actor: &mut Actor,
    dialogue: &Dialogue,
    name: &str,
    input: &serde_json::Map<String, Value>,
) -> Result<String> {
    let claim = name != "skill" || arg(input, "action") == "save";
    check_tool(actor, dialogue, claim).await?;
    match name {
        "work" if arg(input, "action") == "list" => list_work(actor, dialogue).await,
        "work" if arg(input, "action") == "stop" => stop_work(actor, dialogue, input).await,
        "work" => start_work(actor, dialogue, input).await,
        "schedule" => crate::schedule::schedule_tool(actor, &dialogue.companion, input).await,
        "memory" => memory_tool(actor, dialogue, input).await,
        "skill" => crate::skills::skill(actor, &dialogue.companion, input).await,
        _ => Err(invalid("unknown dialogue tool")),
    }
}

async fn list_work(actor: &mut Actor, dialogue: &Dialogue) -> Result<String> {
    let sessions = sqlx::query_scalar::<_, sqlx::types::Json<w::WorkSession>>(
        "SELECT body FROM records WHERE kind='work' AND json_extract(body,'$.companionId')=? ORDER BY id DESC LIMIT 20",
    )
    .bind(&dialogue.companion)
    .fetch_all(&actor.db)
    .await?;
    let summary: Vec<_> = sessions
        .into_iter()
        .map(|work| {
            let recent = work.runs.last().map(|run| {
                json!({
                    "run": run.id, "outcome": run.outcome, "instruction": truncate(&run.instruction, 500),
                    "report": truncate(&run.report, 500)
                })
            });
            json!({"session": work.id, "recent": recent})
        })
        .collect();
    Ok(serde_json::to_string(&summary)?)
}

async fn stop_work(
    actor: &mut Actor,
    dialogue: &Dialogue,
    input: &serde_json::Map<String, Value>,
) -> Result<String> {
    actor
        .stop_session(arg(input, "session"), Some(&dialogue.companion))
        .await?;
    Ok("Work stopped.".into())
}

async fn start_work(
    actor: &mut Actor,
    dialogue: &Dialogue,
    input: &serde_json::Map<String, Value>,
) -> Result<String> {
    let scheduled = dialogue.trigger == Trigger::Schedule;
    if scheduled {
        let companion = actor.companion(&dialogue.companion).await?;
        if let Err(error) = actor
            .selection(&companion, model_selection::Role::Work)
            .await
        {
            dialogue
                .deferred
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(error);
        }
    }
    let receipt = actor
        .submit_work(
            w::WorkInput {
                companion_id: dialogue.companion.clone(),
                session_id: arg(input, "session").into(),
                instruction: arg(input, "instruction").into(),
                ..Default::default()
            },
            scheduled.then_some(dialogue.turn.as_str()),
        )
        .await?;
    Ok(serde_json::to_string(&receipt)?)
}

fn memory_operation(action: &str) -> Result<w::memory_change::Operation> {
    Ok(match action {
        "remember" => w::memory_change::Operation::Remember,
        "correct" => w::memory_change::Operation::Correct,
        "forget" => w::memory_change::Operation::Forget,
        "share" => w::memory_change::Operation::Share,
        "erase" => w::memory_change::Operation::Erase,
        _ => return Err(invalid("invalid memory action")),
    })
}

async fn memory_tool(
    actor: &mut Actor,
    dialogue: &Dialogue,
    input: &serde_json::Map<String, Value>,
) -> Result<String> {
    let query = arg(input, "text");
    let operation = memory_operation(arg(input, "action"))?;
    if dialogue.direct.is_none() {
        return Err(invalid("memory changes require user dialogue"));
    }
    let memory = w::Memory {
        id: arg(input, "id").into(),
        companion_id: dialogue.companion.clone(),
        text: query.into(),
        provenance: format!("dialogue:{}", dialogue.turn),
        importance: input
            .get("importance")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(5),
        shared: input
            .get("shared")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ..Default::default()
    };
    let result = crate::memory::change_memory(
        actor,
        w::MemoryChange {
            operation: operation.into(),
            memory: Some(memory).into(),
            ..Default::default()
        },
    )
    .await?;
    match result.status.as_known() {
        Some(w::memory_change_result::Status::Erased) => Ok(r#"{"status":"erased"}"#.into()),
        Some(w::memory_change_result::Status::Applied) => {
            Ok(serde_json::to_string(&result.memory)?)
        }
        _ => Err(invalid("unknown memory change status")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::Actor;
    use serde_json::{Map, Value, json};

    fn arguments(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    #[tokio::test]
    async fn only_the_group_winner_can_save_a_skill() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                actor.conversations.groups.insert("group".into(), None);
                let dialogue = |name: &str| Dialogue {
                    companion: name.into(),
                    turn: "group".into(),
                    trigger: Trigger::Group,
                    direct: Some("save my skill".into()),
                    cancel: Default::default(),
                    deferred: Default::default(),
                    guide: Default::default(),
                };
                let first = dialogue("first");
                let second = dialogue("second");
                for candidate in [&first, &second] {
                    actor.conversations.turns.insert(
                        candidate.companion.clone(),
                        crate::actor::Turn {
                            id: candidate.turn.clone(),
                            cancel: candidate.cancel.clone(),
                            partial_text: String::new(),
                        },
                    );
                }
                dispatch(
                    actor,
                    &second,
                    "skill",
                    &arguments(json!({"action":"list"})),
                )
                .await?;
                let save = arguments(json!({"action":"save","name":"one","instructions":"one"}));
                dispatch(actor, &first, "skill", &save).await?;
                assert!(dispatch(actor, &second, "skill", &save).await.is_err());
                let owners: Vec<String> = sqlx::query_scalar("SELECT companion_id FROM skills")
                    .fetch_all(&actor.db)
                    .await?;
                assert_eq!(owners, ["first"]);
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[test]
    fn skill_tool_uses_the_stored_skill_fields() -> Result<()> {
        let tools = dialogue_tools(Trigger::User)?;
        let skill = tools
            .iter()
            .find(|tool| tool.name.as_str() == "skill")
            .expect("the dialogue tools include skill");
        let properties = &skill.parameters["properties"];
        assert_eq!(properties["overview"]["type"], "string");
        assert_eq!(properties["instructions"]["type"], "string");
        assert!(properties.get("summary").is_none());
        assert!(properties.get("body").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn skill_saved_with_tool_fields_is_listed_and_fetched() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        let saved = host
            .call(|actor| {
                Box::pin(async move {
                    crate::skills::skill(
                        actor,
                        "ene",
                        &arguments(json!({
                            "action": "save",
                            "name": "brew-tea",
                            "overview": "Steeping tea without bitterness",
                            "instructions": "Boil water, steep three minutes, then pour."
                        })),
                    )
                    .await
                })
            })
            .await?;
        assert_eq!(saved, "Skill saved.");
        let listed = host
            .call(|actor| {
                Box::pin(async move {
                    crate::skills::skill(actor, "ene", &arguments(json!({"action": "list"}))).await
                })
            })
            .await?;
        let listed: Vec<(String, String)> = serde_json::from_str(&listed)?;
        assert_eq!(
            listed,
            [(
                "brew-tea".to_owned(),
                "Steeping tea without bitterness".to_owned()
            )]
        );
        let fetched = host
            .call(|actor| {
                Box::pin(async move {
                    crate::skills::skill(
                        actor,
                        "ene",
                        &arguments(json!({"action":"get","name":"brew-tea"})),
                    )
                    .await
                })
            })
            .await?;
        assert_eq!(fetched, "Boil water, steep three minutes, then pour.");
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
