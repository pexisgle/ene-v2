//! The tools of the dialogue itself, and the one path every call of a turn takes.

use super::{Cause, Dialogue, new_message};
use crate::{
    actor::{Actor, Host},
    agent::ToolOutput,
    error::{invalid, required, tool_failure},
    tools::{Arguments, Caller, Tool, Toolset},
};
use anyhow::Result;
use ene_core::{
    conversation::{Action, Role},
    text::truncate,
};
use ene_rpc as w;
use rig_core::message::ToolCall;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// The dialogue's own tools, in the order the model is offered them: none for a
/// host event, only `work` for a schedule, and all of them for a person.
pub(super) fn dialogue_tools(cause: Cause) -> Result<Vec<Tool>> {
    if cause == Cause::Event {
        return Ok(Vec::new());
    }
    let work = work_tool()?;
    if cause == Cause::Schedule {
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

/// What the `work` tool asks for: one action, and what it needs.
#[derive(Deserialize, JsonSchema)]
struct WorkCall {
    action: WorkAction,
    /// The session to start in, or the one to stop.
    session: Option<String>,
    /// What to have done, for `start`.
    instruction: Option<String>,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WorkAction {
    List,
    Start,
    Stop,
}

impl Arguments for WorkCall {
    /// Listing changes nothing, so it never claims the utterance.
    fn acts(&self) -> bool {
        !matches!(self.action, WorkAction::List)
    }
}

fn work_tool() -> Result<Tool> {
    Tool::turn::<WorkCall>(
        "work",
        "List delegated work, start it, or stop a session. Start work for anything that needs a tool you do not have here, such as operating the screen, running commands or a plugin's tools; work has them. A start that names a session continues it. Before stop, list the work when you are not sure of its session ID.",
        async move |actor, caller, call| {
            let dialogue = caller.dialogue()?;
            match call.action {
                WorkAction::List => list_work(actor, dialogue).await,
                WorkAction::Start => start_work(actor, dialogue, call).await,
                WorkAction::Stop => {
                    let session = required(call.session, "work stop requires a session")?;
                    actor
                        .stop_session(&session, Some(&dialogue.companion))
                        .await?;
                    Ok("Work stopped.".into())
                }
            }
        },
    )
}

fn schedule_tool() -> Result<Tool> {
    Tool::turn::<crate::schedule::ScheduleCall>(
        "schedule",
        "Create, list or delete once-only and cron schedules",
        async move |actor, caller, call| {
            crate::schedule::schedule_tool(actor, caller.companion(), call).await
        },
    )
}

/// What the `memory` tool asks for: one action, and what it needs.
#[derive(Deserialize, JsonSchema)]
struct MemoryCall {
    action: MemoryAction,
    /// The memory to act on, for every action but `remember`.
    id: Option<String>,
    /// What to keep, for `remember` and `correct`.
    text: Option<String>,
    /// How much it matters, from zero to ten.
    importance: Option<u32>,
    /// Whether other companions may read it, for `remember` and `share`.
    shared: Option<bool>,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum MemoryAction {
    Remember,
    Correct,
    Forget,
    Share,
    Erase,
}

impl Arguments for MemoryCall {}

fn memory_tool() -> Result<Tool> {
    Tool::turn::<MemoryCall>(
        "memory",
        "Remember, correct, forget, share or erase memories",
        async move |actor, caller, call| change_memory(actor, caller.dialogue()?, call).await,
    )
}

/// Runs one call of the turn and journals it as the turn's action: the path every
/// call takes, the head's and the quick reply's alike.
///
/// The action is journalled whatever the call answers, since the history must
/// show what the turn did.
pub(super) async fn execute_tool(
    host: &Host,
    dialogue: &Arc<Dialogue>,
    tools: &Toolset,
    call: &ToolCall,
) -> Result<ToolOutput> {
    let caller = Caller::Dialogue(Arc::clone(dialogue));
    // Boxed so running and journalling a call does not grow every future that
    // awaits one.
    let result = Box::pin(tools.call(host, &caller, call)).await;
    Box::pin(keep_action(host, dialogue, call, &result)).await;
    result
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
    dialogue: &Arc<Dialogue>,
    call: &ToolCall,
    result: &Result<ToolOutput>,
) {
    let output = match result {
        Ok(output) => output.text.clone(),
        Err(error) => tool_failure(error),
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
    let message = new_message(&dialogue.turn, Role::Action, text);
    let dialogue = Arc::clone(dialogue);
    let kept = host
        .call(async move |actor| {
            if actor.is_current_turn(&dialogue) {
                actor.append_turn(&dialogue, message).await?;
            }
            Ok(())
        })
        .await;
    if let Err(error) = kept {
        tracing::debug!(%error, "the call was not journalled");
    }
}

/// Refuses a call of a turn that is over. One that `acts` claims the utterance,
/// which ends the turns of the other companions that heard it.
pub(crate) async fn check_tool(
    actor: &mut Actor,
    dialogue: &Arc<Dialogue>,
    acts: bool,
) -> Result<()> {
    let current = if acts {
        actor.claim(dialogue).await
    } else {
        actor.is_current_turn(dialogue)
    };
    if !current {
        return Err(invalid("dialogue turn is no longer active"));
    }
    Ok(())
}

async fn list_work(actor: &mut Actor, dialogue: &Dialogue) -> Result<String> {
    let mut db = actor.db.acquire().await?;
    let sessions = crate::work::recent(&mut db, &dialogue.companion, 20).await?;
    drop(db);
    let summary: Vec<_> = sessions
        .into_iter()
        .map(|session| {
            let run = session.run;
            json!({
                "session": session.id,
                "recent": {
                    "run": run.id,
                    "state": run.state,
                    "instruction": truncate(&run.instruction, 500),
                    "report": truncate(&run.report, 500),
                }
            })
        })
        .collect();
    Ok(serde_json::to_string(&summary)?)
}

async fn start_work(actor: &mut Actor, dialogue: &Dialogue, call: WorkCall) -> Result<String> {
    let instruction = required(call.instruction, "work start requires an instruction")?;
    // Starting the work answers the schedule, so the entry goes with it.
    let entry = (dialogue.cause == Cause::Schedule).then_some(dialogue.turn.as_str());
    let submitted = actor
        .submit_work(
            &dialogue.companion,
            &call.session.unwrap_or_default(),
            instruction,
            entry,
        )
        .await?;
    Ok(serde_json::to_string(&submitted)?)
}

async fn change_memory(actor: &mut Actor, dialogue: &Dialogue, call: MemoryCall) -> Result<String> {
    use w::memory_change::{Change, Correct, Remember, Share};
    let companion_id = dialogue.companion.clone();
    let id = required(call.id, "this memory action requires an id");
    let fact = required(call.text, "this memory action requires text").map(|text| w::MemoryFact {
        text,
        importance: call.importance.unwrap_or(5),
        provenance: format!("dialogue:{}", dialogue.turn),
        ..Default::default()
    });
    let change: Change = match call.action {
        MemoryAction::Remember => Remember {
            fact: fact?.into(),
            shared: call.shared.unwrap_or(false),
            ..Default::default()
        }
        .into(),
        MemoryAction::Correct => Correct {
            id: id?,
            fact: fact?.into(),
            ..Default::default()
        }
        .into(),
        MemoryAction::Forget => Change::Forget(id?),
        MemoryAction::Share => Share {
            id: id?,
            shared: call.shared.unwrap_or(true),
            ..Default::default()
        }
        .into(),
        MemoryAction::Erase => {
            let erasure = w::MemoryErasure {
                companion_id,
                id: id?,
                ..Default::default()
            };
            crate::memory::erase(actor, erasure).await?;
            return Ok("Memory erased.".into());
        }
    };
    let change = w::MemoryChange {
        companion_id,
        change: Some(change),
        ..Default::default()
    };
    let memory = crate::memory::change(actor, change).await?;
    Ok(serde_json::to_string(&memory)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestHost, column, heard, refusal};
    use rig_core::message::{ToolFunction, ToolName};
    use serde_json::Value;

    fn call(name: &str, arguments: Value) -> ToolCall {
        let name = ToolName::new(name).expect("a tool name");
        ToolCall::from_wire("call".to_owned(), ToolFunction::new(name, arguments))
    }

    /// The tools one cause is offered, by the name the model calls them.
    #[test]
    fn a_cause_offers_its_own_tools() -> Result<()> {
        let names = |cause| {
            let mut tools = Toolset::default();
            tools.extend(dialogue_tools(cause)?);
            Ok::<Vec<String>, anyhow::Error>(
                tools
                    .definitions()
                    .into_iter()
                    .map(|definition| definition.name.as_str().to_owned())
                    .collect(),
            )
        };
        assert_eq!(names(Cause::Event)?, Vec::<String>::new());
        assert_eq!(names(Cause::Schedule)?, ["work"]);
        assert_eq!(
            names(Cause::Typed)?,
            ["work", "schedule", "memory", "memory_search", "skill"]
        );
        assert_eq!(names(Cause::Typed)?, names(Cause::Spoken { alone: true })?);
        Ok(())
    }

    /// Every tool of the host's own reads as one plain object: a provider that
    /// refuses a top-level `oneOf` still takes it, and the model sees the fields
    /// themselves rather than a reference to them.
    #[test]
    fn every_tool_of_the_host_declares_a_plain_object() -> Result<()> {
        let mut tools = Toolset::default();
        tools.extend(dialogue_tools(Cause::Typed)?);
        tools.push(crate::tools::progress()?);
        tools.push(crate::tools::watch()?);
        tools.push(crate::tools::mind_read()?);
        let mut named = Vec::new();
        for definition in tools.definitions() {
            let schema = &definition.parameters;
            assert_eq!(schema["type"], "object", "{}", definition.name);
            for refused in ["oneOf", "anyOf", "allOf", "$ref"] {
                assert!(
                    schema.get(refused).is_none(),
                    "{} declares a top-level {refused}",
                    definition.name
                );
            }
            named.push(definition.name.as_str().to_owned());
        }
        assert_eq!(named.len(), 8, "every tool of the host's own: {named:?}");
        Ok(())
    }

    /// An action the model asked for without what it needs is refused by the
    /// name of what is missing, so it can send the call again.
    #[tokio::test]
    async fn an_action_without_what_it_needs_is_refused_by_name() -> Result<()> {
        let host = TestHost::new().await?;
        let mut tools = Toolset::default();
        tools.extend(dialogue_tools(Cause::Typed)?);
        let dialogue = host
            .call(async |actor| Ok(heard(actor, "ene", "turn", Cause::Typed, "")))
            .await?;
        let caller = Caller::Dialogue(dialogue);
        for (name, arguments, field) in [
            ("work", json!({"action": "start"}), "instruction"),
            ("work", json!({"action": "stop"}), "session"),
            ("schedule", json!({"action": "create"}), "instruction"),
            ("schedule", json!({"action": "delete"}), "id"),
            ("memory", json!({"action": "remember"}), "text"),
            ("memory", json!({"action": "forget"}), "id"),
            ("memory", json!({"action": "erase"}), "id"),
        ] {
            let call = call(name, arguments);
            let reason = refusal(tools.call(&host, &caller, &call).await);
            assert!(reason.contains(field), "{name}: {reason}");
        }
        Ok(())
    }

    /// Two companions that heard one utterance, each in its own turn.
    async fn group(host: &TestHost) -> Result<[Caller; 2]> {
        host.call(async |actor| {
            for id in ["first", "second"] {
                let companion = w::Companion {
                    id: id.into(),
                    name: id.into(),
                    ..Default::default()
                };
                actor.put_companion(companion).await?;
            }
            Ok(["first", "second"].map(|companion| {
                let cause = Cause::Spoken { alone: false };
                Caller::Dialogue(heard(actor, companion, "group", cause, "save my skill"))
            }))
        })
        .await
    }

    /// Everyone who heard an utterance may read for it, and only the first that
    /// changes something goes on: the turns of the others end there.
    #[tokio::test]
    async fn a_reading_claims_no_utterance_and_a_change_does() -> Result<()> {
        let host = TestHost::new().await?;
        let mut tools = Toolset::default();
        tools.extend(dialogue_tools(Cause::Typed)?);
        let [first, second] = group(&host).await?;
        for (name, arguments) in [
            ("work", json!({"action": "list"})),
            ("schedule", json!({"action": "list"})),
            ("skill", json!({"action": "list"})),
            ("memory_search", json!({"query": "notes"})),
        ] {
            let reading = call(name, arguments);
            for caller in [&first, &second] {
                tools.call(&host, caller, &reading).await?;
            }
        }
        let skill = json!({"action": "save", "name": "one", "instructions": "one"});
        let change = call("skill", skill);
        tools.call(&host, &first, &change).await?;
        assert_eq!(
            refusal(tools.call(&host, &second, &change).await),
            "dialogue turn is no longer active"
        );
        let owners: Vec<String> = host
            .call(async |actor| column(&actor.db, "SELECT companion_id FROM skills").await)
            .await?;
        assert_eq!(owners, ["first"]);
        Ok(())
    }
}
