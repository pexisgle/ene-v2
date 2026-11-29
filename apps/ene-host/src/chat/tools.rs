use crate::device::DeviceCommands as _;
use crate::schedule::ScheduleCommands as _;
use crate::work::WorkCommands as _;

use super::*;

pub(super) fn dialogue_tools(trigger: Trigger) -> Result<Vec<ToolDefinition>> {
    [
        ("work", "List delegated work, start or update it, or stop a session", json!({"action":{"enum":["list","start","update","stop"]},"session":{"type":"string"},"instruction":{"type":"string"}})),
        ("schedule", "Create, list or delete once-only and cron schedules", json!({"action":{"enum":["create","list","delete"]},"id":{"type":"string"},"instruction":{"type":"string"},"at":{"type":"string"},"cron":{"type":"string"},"zone":{"type":"string"}})),
        ("memory", "Search, remember, correct, forget, share or erase memories", json!({"action":{"enum":["search","remember","correct","forget","share","erase"]},"id":{"type":"string"},"revision":{"type":"integer"},"text":{"type":"string"},"importance":{"type":"integer","minimum":0,"maximum":10},"shared":{"type":"boolean"}})),
        ("policy", "List pending cards or resolve a directly stated approval. Include exact words from the latest user input.", json!({"action":{"enum":["list","allow","deny","add_text"]},"id":{"type":"string"},"quote":{"type":"string"},"text":{"type":"string"}})),
        ("skill", "List reusable skills, read one, or record a proven procedure", json!({"action":{"enum":["list","get","save"]},"name":{"type":"string"},"overview":{"type":"string"},"instructions":{"type":"string"}})),
        ("body", "Request a gesture, gaze direction or perch position for this companion", json!({"capability":{"enum":["body.motion","body.expression","body.look_at","body.perch"]},"name":{"type":"string"},"yaw_deg":{"type":"number","minimum":-90,"maximum":90},"pitch_deg":{"type":"number","minimum":-60,"maximum":60},"reset":{"type":"boolean"},"x":{"type":"number"},"y":{"type":"number"},"monitor":{"type":"string"},"posture":{"enum":["sit_idle","sit_swing_legs","idle"]}})),
    ].into_iter().filter(|(name, _, _)| {
        match trigger {
            Trigger::Event => *name == "body",
            Trigger::Schedule => matches!(*name, "work" | "body"),
            _ => true,
        }
    }).map(|(name, description, properties)| Ok(ToolDefinition::new(
        ToolName::new(name)?, description, json!({"type":"object","properties":properties,"additionalProperties":false}),
    ))).collect()
}

/// The device arguments for one `body` request.
///
/// A motion or a face is addressed by preset name, while gaze and perch carry
/// their own fields; only the keys the declared schema knows are forwarded.
fn body_arguments(
    capability: &str,
    input: &serde_json::Map<String, Value>,
) -> serde_json::Map<String, Value> {
    let keys: &[&str] = match capability {
        "body.look_at" => &["yaw_deg", "pitch_deg", "reset"],
        "body.perch" => &["x", "y", "monitor", "posture"],
        _ => &["name"],
    };
    keys.iter()
        .filter_map(|key| {
            input
                .get(*key)
                .map(|value| ((*key).to_owned(), value.clone()))
        })
        .collect()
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
    host.call(move |actor| Box::pin(async move { dispatch(actor, &dialogue, &name, &input).await }))
        .await
}

async fn dispatch(
    actor: &mut Actor,
    dialogue: &Dialogue,
    name: &str,
    input: &serde_json::Map<String, Value>,
) -> Result<String> {
    if dialogue.cancel.is_cancelled()
        || !actor
            .turns
            .get(&dialogue.companion)
            .is_some_and(|turn| turn.id == dialogue.turn)
    {
        return Err(invalid("dialogue turn is no longer active"));
    }
    if matches!(name, "work" | "policy" | "schedule" | "memory") && !actor.claim(dialogue) {
        return Err(invalid("another companion owns this utterance"));
    }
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
        "body" => body_tool(actor, dialogue, input).await,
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
    if arg(input, "action") == "search" {
        return Ok(serde_json::to_string(
            &actor
                .search_memories(w::MemoryQuery {
                    companion_id: dialogue.companion.clone(),
                    query: query.into(),
                    limit: 10,
                    ..Default::default()
                })
                .await?,
        )?);
    }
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
    Ok(serde_json::to_string(
        &actor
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
            .await?,
    )?)
}

async fn body_tool(
    actor: &mut Actor,
    dialogue: &Dialogue,
    input: &serde_json::Map<String, Value>,
) -> Result<String> {
    let capability = arg(input, "capability").to_owned();
    let args = body_arguments(&capability, input);
    actor
        .gesture(&dialogue.companion, &capability, args)
        .await?;
    Ok("Gesture queued.".into())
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
