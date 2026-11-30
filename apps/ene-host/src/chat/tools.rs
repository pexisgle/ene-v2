use crate::schedule::ScheduleCommands as _;
use crate::work::WorkCommands as _;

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
        "List delegated work, start or update it, or stop a session",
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
                "revision": {"type": "integer"},
                "text": {"type": "string"},
                "importance": {"type": "integer", "minimum": 0, "maximum": 10},
                "shared": {"type": "boolean"},
            }),
        )?,
        define(
            "policy",
            "List pending cards or resolve a directly stated approval. Include exact words from the latest user input.",
            json!({
                "action": {"enum": ["list", "allow", "deny", "add_text"]},
                "id": {"type": "string"},
                "quote": {"type": "string"},
                "text": {"type": "string"},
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

pub(super) async fn execute_tool(
    host: Host,
    dialogue: std::sync::Arc<Dialogue>,
    call: ToolCall,
) -> Result<String> {
    let input = call.function.arguments;
    let name = call.function.name;
    if name.as_str().starts_with("device_") {
        return super::capabilities::invoke(&host, &dialogue, name.as_str(), input).await;
    }
    if name.as_str() == "memory" && arg(&input, "action") == "search" {
        host.call({
            let dialogue = dialogue.clone();
            move |actor| Box::pin(async move { check_tool(actor, &dialogue, "memory").await })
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
    host.call(move |actor| Box::pin(async move { dispatch(actor, &dialogue, &name, &input).await }))
        .await
}

async fn check_tool(actor: &mut Actor, dialogue: &Dialogue, name: &str) -> Result<()> {
    if dialogue.cancel.is_cancelled()
        || !actor
            .turns
            .get(&dialogue.companion)
            .is_some_and(|turn| turn.id == dialogue.turn)
    {
        return Err(invalid("dialogue turn is no longer active"));
    }
    if matches!(name, "work" | "policy" | "schedule" | "memory") && !actor.claim(dialogue).await {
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
    check_tool(actor, dialogue, name).await?;
    match name {
        "work" if arg(input, "action") == "list" => list_work(actor, dialogue).await,
        "work" if arg(input, "action") == "stop" => stop_work(actor, dialogue, input).await,
        "work" => start_work(actor, dialogue, input).await,
        "schedule" => actor.schedule_tool(&dialogue.companion, input).await,
        "memory" => memory_tool(actor, dialogue, input).await,
        "policy" => crate::approval::policy_tool(actor, dialogue, input).await,
        "skill" => {
            use crate::skills::SkillCommands as _;
            actor.skill(&dialogue.companion, input).await
        }
        _ => Err(invalid("unknown dialogue tool")),
    }
}

async fn list_work(actor: &mut Actor, dialogue: &Dialogue) -> Result<String> {
    let mut db = actor.db.acquire().await?;
    let sessions = store::list::<w::WorkSession>(&mut db, "work").await?;
    let summary: Vec<_> = sessions
        .into_iter()
        .filter(|work| work.companion_id == dialogue.companion)
        .rev()
        .take(20)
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
    if dialogue.scheduled {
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
        .send_work(w::WorkInput {
            mutation: if dialogue.scheduled {
                Some(w::Mutation {
                    request_key: crate::schedule::work_key(&dialogue.turn),
                    ..Default::default()
                })
                .into()
            } else {
                mutation()
            },
            companion_id: dialogue.companion.clone(),
            session_id: arg(input, "session").into(),
            instruction: arg(input, "instruction").into(),
            ..Default::default()
        })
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
    let result = actor
        .change_memory(w::MemoryChange {
            operation: operation.into(),
            memory: Some(memory).into(),
            mutation: Some(w::Mutation {
                request_key: id(),
                revision: input.get("revision").and_then(Value::as_i64).unwrap_or(0),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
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
    use crate::skills::SkillCommands as _;
    use serde_json::{Map, Value, json};

    fn arguments(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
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
        std::fs::create_dir_all(state.path().join("conversations"))?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        let saved = host
            .call(|actor| {
                Box::pin(async move {
                    actor
                        .skill(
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
                    actor
                        .skill("ene", &arguments(json!({"action": "list"})))
                        .await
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
                    actor
                        .skill("ene", &arguments(json!({"action":"get","name":"brew-tea"})))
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
