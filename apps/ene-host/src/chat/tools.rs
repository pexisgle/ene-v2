use super::*;
use crate::tools::{Caller, Tool, Toolset};

/// The dialogue's own tools, in the order the model is offered them: none for a
/// host event, only `work` for a schedule, and all of them for a person.
pub(super) fn dialogue_tools(trigger: Trigger) -> Result<Vec<Tool>> {
    if trigger == Trigger::Event {
        return Ok(Vec::new());
    }
    let work = work_tool()?;
    if trigger == Trigger::Schedule {
        return Ok(vec![work]);
    }
    Ok(vec![
        work,
        schedule_tool()?,
        memory_tool()?,
        crate::tools::memory_search()?,
        crate::tools::skill()?,
    ])
}

/// One string argument of a tool call, empty when the model left it out.
fn arg<'a>(input: &'a serde_json::Map<String, Value>, key: &str) -> &'a str {
    input.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn work_tool() -> Result<Tool> {
    crate::tools::actor_tool(
        "work",
        "List delegated work, start or update it, or stop a session. Start work for anything that needs a tool you do not have here, such as operating the screen, running commands or a plugin's tools; work has them. Before stop, list the work when you are not sure of its session ID.",
        json!({
            "type": "object",
            "properties": {
                "action": {"enum": ["list", "start", "update", "stop"]},
                "session": {"type": "string"},
                "instruction": {"type": "string"},
            },
            "additionalProperties": false
        }),
        |actor, caller, input| {
            Box::pin(async move {
                caller.check(actor, true).await?;
                let dialogue = caller.dialogue()?.clone();
                match arg(&input, "action") {
                    "list" => list_work(actor, &dialogue).await,
                    "stop" => stop_work(actor, &dialogue, &input).await,
                    _ => start_work(actor, &dialogue, &input).await,
                }
            })
        },
    )
}

fn schedule_tool() -> Result<Tool> {
    crate::tools::actor_tool(
        "schedule",
        "Create, list or delete once-only and cron schedules",
        json!({
            "type": "object",
            "properties": {
                "action": {"enum": ["create", "list", "delete"]},
                "id": {"type": "string"},
                "instruction": {"type": "string"},
                "at": {"type": "string"},
                "cron": {"type": "string"},
                "zone": {"type": "string"},
            }
        }),
        |actor, caller, input| {
            Box::pin(async move {
                caller.check(actor, true).await?;
                let companion = caller.companion().to_owned();
                crate::schedule::schedule_tool(actor, &companion, &input).await
            })
        },
    )
}

fn memory_tool() -> Result<Tool> {
    crate::tools::actor_tool(
        "memory",
        "Remember, correct, forget, share or erase memories",
        json!({
            "type": "object",
            "properties": {
                "action": {"enum": ["remember", "correct", "forget", "share", "erase"]},
                "id": {"type": "string"},
                "text": {"type": "string"},
                "importance": {"type": "integer", "minimum": 0, "maximum": 10},
                "shared": {"type": "boolean"},
            }
        }),
        |actor, caller, input| {
            Box::pin(async move {
                caller.check(actor, true).await?;
                let dialogue = caller.dialogue()?.clone();
                memory_change(actor, &dialogue, &input).await
            })
        },
    )
}

/// Runs one call of the turn and journals it as the turn's action, which is the
/// one path every call takes: the head's, the quick reply's and the device
/// capabilities.
///
/// The action is journalled whatever the call answers, since the history must
/// show what the turn did; the call's own output, or its failure, is what it
/// answers the model with.
pub(super) async fn execute_tool(
    host: Host,
    dialogue: std::sync::Arc<Dialogue>,
    tools: &Toolset,
    call: ToolCall,
) -> Result<crate::model::ToolOutput> {
    // Boxed so running and journalling a call does not grow every future that
    // awaits one.
    let result = Box::pin(run_tool(&host, &dialogue, tools, &call)).await;
    Box::pin(keep_action(&host, &dialogue, &call, &result)).await;
    result
}

async fn run_tool(
    host: &Host,
    dialogue: &std::sync::Arc<Dialogue>,
    tools: &Toolset,
    call: &ToolCall,
) -> Result<crate::model::ToolOutput> {
    // A turn that acted has answered: what the speaker says next is new.
    let companion = dialogue.companion.clone();
    host.call(move |actor| {
        Box::pin(async move {
            actor.conversations.unanswered.remove(&companion);
            Ok(())
        })
    })
    .await?;
    let caller = Caller::Dialogue(dialogue.clone());
    tools.call(host, &caller, call.clone()).await
}

/// How much of a call's output the history keeps: the model already read all of
/// it, and the history only has to show what the call did.
const ACTION_OUTPUT_CHARS: usize = 2_000;

/// Journals the call as the turn's action, while the turn is still the
/// companion's current one: a call a superseded turn made belongs to nothing
/// the companion said.
///
/// A journal that refuses the action leaves the turn as it was; the call itself
/// already ran. The history keeps the text alone, never a picture the call
/// returned.
async fn keep_action(
    host: &Host,
    dialogue: &std::sync::Arc<Dialogue>,
    call: &ToolCall,
    result: &Result<crate::model::ToolOutput>,
) {
    let output = match result {
        Ok(output) => output.text.clone(),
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

/// Whether the turn that speaks may still act, and whether it may claim the
/// utterance: a superseded or group-losing turn may not.
pub(crate) async fn check_tool(actor: &mut Actor, dialogue: &Dialogue, claim: bool) -> Result<()> {
    if dialogue.cancel.is_cancelled() || !actor.is_current_turn(dialogue) {
        return Err(invalid("dialogue turn is no longer active"));
    }
    if claim && !actor.claim(dialogue).await {
        return Err(invalid("another companion owns this utterance"));
    }
    Ok(())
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

async fn memory_change(
    actor: &mut Actor,
    dialogue: &Dialogue,
    input: &serde_json::Map<String, Value>,
) -> Result<String> {
    let query = arg(input, "text");
    let operation = memory_operation(arg(input, "action"))?;
    if dialogue.direct().is_none() {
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

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall::from_wire(
            "call".to_owned(),
            rig_core::message::ToolFunction::new(
                rig_core::message::ToolName::new(name).expect("a tool name"),
                arguments,
            ),
        )
    }

    /// The tools one trigger is offered, by the name the model calls them.
    #[test]
    fn a_trigger_offers_its_own_tools() -> Result<()> {
        let names = |trigger| {
            let mut tools = Toolset::new();
            tools.extend(dialogue_tools(trigger)?);
            Ok::<Vec<String>, anyhow::Error>(
                tools
                    .definitions()
                    .into_iter()
                    .map(|definition| definition.name.as_str().to_owned())
                    .collect(),
            )
        };
        assert_eq!(names(Trigger::Event)?, Vec::<String>::new());
        assert_eq!(names(Trigger::Schedule)?, ["work"]);
        assert_eq!(
            names(Trigger::User)?,
            ["work", "schedule", "memory", "memory_search", "skill"]
        );
        Ok(())
    }

    /// Recording a skill claims the utterance, so only the group's winner does
    /// it, while listing changes nothing and either companion may.
    #[tokio::test]
    async fn only_the_group_winner_can_save_a_skill() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        let mut tools = Toolset::new();
        tools.push(crate::tools::skill()?);
        let (first, second) = host
            .call(|actor| {
                Box::pin(async move {
                    actor.conversations.groups.insert("group".into(), None);
                    let dialogue = |name: &str| {
                        std::sync::Arc::new(Dialogue {
                            companion: name.into(),
                            turn: "group".into(),
                            trigger: Trigger::Group,
                            input: "save my skill".into(),
                            cancel: Default::default(),
                            deferred: Default::default(),
                            guide: Default::default(),
                        })
                    };
                    let (first, second) = (dialogue("first"), dialogue("second"));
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
                    Ok::<_, anyhow::Error>((first, second))
                })
            })
            .await?;
        tools
            .call(
                &host,
                &Caller::Dialogue(second.clone()),
                call("skill", json!({"action": "list"})),
            )
            .await?;
        let save = call(
            "skill",
            json!({"action":"save","name":"one","instructions":"one"}),
        );
        tools
            .call(&host, &Caller::Dialogue(first), save.clone())
            .await?;
        assert!(
            tools
                .call(&host, &Caller::Dialogue(second), save)
                .await
                .is_err(),
            "the loser of the group records nothing"
        );
        let owners: Vec<String> = host
            .call(|actor| {
                Box::pin(async move {
                    Ok::<_, anyhow::Error>(
                        sqlx::query_scalar("SELECT companion_id FROM skills")
                            .fetch_all(&actor.db)
                            .await?,
                    )
                })
            })
            .await?;
        assert_eq!(owners, ["first"]);
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[test]
    fn skill_tool_uses_the_stored_skill_fields() -> Result<()> {
        let mut tools = Toolset::new();
        tools.push(crate::tools::skill()?);
        let definitions = tools.definitions();
        let skill = definitions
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
}
