//! The standard actions the settings screen calls, and the tools the companion
//! itself calls.
//!
//! `memory.v1` pages and edits the episodic memories, the two premise memos and
//! `Growth`, and reads or writes `Mind`; `skill.v1` does the same for `SKILL.md`
//! documents, saving to the person's own `settings/skills/`.
//!
//! The `memory` tool is pinned to the dialogue head and acts for the calling
//! companion only, since the companion id comes from the call and never from the
//! arguments. `skill_manage` and `context_memory` belong to the hands and never
//! write the person's own skills. A premise or environment memo is never cut
//! short with an ellipsis — half a memo reads as a wrong fact — so an addition
//! that would not fit hands the whole current text back with the limit.
//!
//! A failure the settings screen can act on answers a typed `ActionError`: a
//! stale revision is `ChangedElsewhere`, a missing item is `NotFound`, and a bad
//! value names its field.

mod memory;
mod mind;
mod skills;
mod tools;

use anyhow::Result;
use ene_plugin_abi::actions::{ActionError, SkillListResponse, memory_actions, skill_actions};
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::PluginToolCall;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::plugin::MemoryPlugin;
use crate::storage;

/// The name of the head's memory tool.
const MEMORY_TOOL: &str = "memory";
/// The name of the hands' skill tool.
const SKILL_TOOL: &str = "skill_manage";
/// The name of the hands' environment memo tool.
const CONTEXT_TOOL: &str = "context_memory";

/// Runs one standard action, keeping a typed `ActionError` its meaning.
pub(crate) async fn invoke_action(
    plugin: &MemoryPlugin,
    action: &str,
    params: Value,
) -> Result<Value> {
    run_action(plugin, action, params)
        .await
        .map_err(anyhow::Error::new)
}

/// One action's typed answer.
type Answered = std::result::Result<Value, ActionError>;

/// Runs one standard action.
async fn run_action(plugin: &MemoryPlugin, action: &str, params: Value) -> Answered {
    let context = plugin.context().map_err(internal)?;
    match action {
        memory_actions::LIST => answer(memory::memory_list(&context, from(params)?).await?),
        memory_actions::UPDATE => {
            answer(memory::memory_update(plugin, &context, from(params)?).await?)
        }
        memory_actions::DELETE => {
            memory::memory_delete(plugin, &context, from(params)?).await?;
            Ok(Value::Null)
        }
        memory_actions::MIND_GET => answer(mind::mind_get(&context, from(params)?).await?),
        memory_actions::MIND_UPDATE => answer(mind::mind_update(&context, from(params)?).await?),
        skill_actions::LIST => {
            let skills = crate::skills::listed(context.data_dir()).map_err(internal)?;
            answer(SkillListResponse { skills })
        }
        skill_actions::GET => answer(skills::skill_get(&context, &from(params)?)?),
        skill_actions::SAVE => answer(skills::skill_save(&context, &from(params)?)?),
        skill_actions::DELETE => {
            skills::skill_delete(&context, &from(params)?)?;
            Ok(Value::Null)
        }
        other => Err(ActionError::not_found(format!(
            "ene.memory has no action `{other}`"
        ))),
    }
}

/// Parses one action's parameters.
fn from<T: DeserializeOwned>(params: Value) -> std::result::Result<T, ActionError> {
    serde_json::from_value(params).map_err(internal)
}

/// One action's answer as JSON.
fn answer<T: serde::Serialize>(value: T) -> Answered {
    serde_json::to_value(value).map_err(internal)
}

/// A failure no request field is to blame for.
fn internal(error: impl std::fmt::Display) -> ActionError {
    ActionError::invalid_input(error.to_string())
}

/// The write that landed under this one wins: the screen reads the item again.
fn changed_elsewhere(id: &str) -> ActionError {
    ActionError::changed_elsewhere(format!("`{id}` changed while it was being saved"))
}

/// The caller's revision check: a stale one loses to the person's own edit.
fn check_revision(
    id: &str,
    current: u64,
    base: Option<u64>,
) -> std::result::Result<(), ActionError> {
    if let Some(base) = base
        && base != current
    {
        return Err(ActionError::changed_elsewhere(format!(
            "`{id}` is at revision {current}, not {base}"
        )));
    }
    Ok(())
}

/// One bounded text, trimmed, or the typed refusal the screen acts on.
fn within(text: &str, what: &str) -> std::result::Result<String, ActionError> {
    if storage::fits(text, storage::PREMISE_BUDGET) {
        return Ok(text.trim().to_owned());
    }
    Err(ActionError::invalid(
        "text",
        format!(
            "{what} holds at most {} characters: {}",
            storage::PREMISE_BUDGET,
            storage::char_count(text)
        ),
    ))
}

/// Runs one of the plugin's own tools.
pub(crate) async fn call_tool(
    plugin: &MemoryPlugin,
    call: PluginToolCall,
) -> Result<ToolCallOutput> {
    match call.name.as_str() {
        MEMORY_TOOL => tools::memory_tool(plugin, call).await,
        SKILL_TOOL => tools::skill_tool(plugin, call).await,
        CONTEXT_TOOL => tools::context_tool(plugin, call).await,
        other => Ok(error_output(format!("ene.memory has no tool `{other}`"))),
    }
}

/// The answer an addition that would overflow its memo gets: the whole current
/// text, the limit, and the call that replaces all of it.
fn overflow_output(label: &str, current: &str, limit: usize, rewrite_with: &str) -> ToolCallOutput {
    error_output(format!(
        "{label}は {limit} 文字までです。途中で切らずに書き直すため、いまの本文を次に示します。\
全体を {limit} 文字以内に書き直し、{rewrite_with} で置き換えてください。\n---\n{}\n---",
        current.trim()
    ))
}

/// A tool answer that says what happened.
fn text_output(text: impl Into<String>) -> ToolCallOutput {
    ToolCallOutput {
        text: text.into(),
        is_error: false,
        blob_ids: Vec::new(),
    }
}

/// A tool answer that says why nothing happened.
fn error_output(text: impl Into<String>) -> ToolCallOutput {
    ToolCallOutput {
        text: text.into(),
        is_error: true,
        blob_ids: Vec::new(),
    }
}
