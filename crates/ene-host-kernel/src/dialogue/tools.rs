//! The internal tools one turn may run: the kernel's own `session_search` and
//! `quiet`, and the approved `head_pinned` plugin tools, each audited through
//! the `after_tool` hook.

use super::{QUIET, SESSION_SEARCH, TurnContext, TurnPlan};
use crate::{
    KernelInner,
    error::{KernelError, KernelResult},
    settings,
};
use ene_domain::safety::{CallScope, CallTarget, FrozenCall};
use ene_plugin_abi::{
    hooks::{AfterToolInput, ToolCallOutput, ToolOutcome},
    host::PluginToolCall,
    model::ToolCall,
};
use jiff::Timestamp;
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Runs one internal tool call and audits it.
///
/// The call is frozen before anything runs, so the audit records the call that
/// ran. A `head_pinned` tool runs straight away: it never leaves the machine, has
/// no command and the person approved it by name, so no `before_tool` hook is
/// asked. Any other name is refused here.
pub(super) async fn run_tool(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    call: &ToolCall,
    cancel: &CancellationToken,
) -> ToolCallOutput {
    let started = std::time::Instant::now();
    let name = call.function.name.as_str();
    let scope = CallScope::DialogueTurn {
        turn_id: context.turn_id.clone(),
    };
    let arguments = call.function.arguments_value();
    let owner = context.prepared.pinned_owners.get(name).cloned();
    let target = match &owner {
        Some(plugin_id) => CallTarget::Plugin {
            plugin_id: plugin_id.clone(),
        },
        None => CallTarget::Core,
    };
    let frozen = FrozenCall::new(target, name.to_owned(), arguments.clone(), scope);
    // Whether this turn answers the person's own words, which is what tells a
    // tool whether it acts for them.
    let asked_by_person = context.answering;
    // The definition the head was shown, so the audit of the run reads the call
    // that ran against the tool the model picked.
    let tool = context
        .prepared
        .tools
        .iter()
        .find(|tool| tool.name == name)
        .cloned();
    let (outcome, refused) = match &owner {
        Some(_) => (
            match inner
                .plugins
                .call_tool(
                    PluginToolCall {
                        name: name.to_owned(),
                        arguments,
                        scope: Some(frozen.scope().clone()),
                        companion_id: Some(context.plan.companion_id.clone()),
                        asked_by_person,
                    },
                    cancel,
                )
                .await
            {
                Ok((_, output)) => output,
                Err(error) => failed(&error),
            },
            false,
        ),
        None if name == SESSION_SEARCH || name == QUIET => {
            (core_call(inner, context, call).await, false)
        }
        None => (
            failed(&KernelError::not_found(format!(
                "`{name}` is not a tool the head may call"
            ))),
            true,
        ),
    };
    // The audit outlives the turn: a stop that lands now must not lose the
    // entry of a call that already ran, so the hook is handed its own token.
    inner
        .plugins
        .run_after_tool(
            &AfterToolInput {
                call: frozen,
                outcome: if refused {
                    ToolOutcome::Denied
                } else if outcome.is_error && cancel.is_cancelled() {
                    ToolOutcome::Cancelled
                } else if outcome.is_error {
                    ToolOutcome::Failed
                } else {
                    ToolOutcome::Succeeded
                },
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                summary: Some(outcome.text.chars().take(200).collect()),
                tool,
                answer: None,
            },
            &CancellationToken::new(),
        )
        .await;
    outcome
}

/// Runs one of the kernel's own tools.
async fn core_call(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    call: &ToolCall,
) -> ToolCallOutput {
    let arguments = call.function.arguments_value();
    let output = match call.function.name.as_str() {
        QUIET => quiet(inner, context, &arguments).await,
        _ => session_search(inner, context.plan, &arguments).await,
    };
    match output {
        Ok(text) => ToolCallOutput {
            text,
            is_error: false,
            blob_ids: Vec::new(),
        },
        Err(error) => failed(&error),
    }
}

fn failed(error: &KernelError) -> ToolCallOutput {
    ToolCallOutput {
        text: error.message.clone(),
        is_error: true,
        blob_ids: Vec::new(),
    }
}

/// Searches this companion's own timeline.
async fn session_search(
    inner: &Arc<KernelInner>,
    plan: &TurnPlan,
    arguments: &Value,
) -> KernelResult<String> {
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| KernelError::invalid("query", "`session_search` needs a query"))?;
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(5, |limit| u32::try_from(limit).unwrap_or(5));
    let hits = inner
        .store
        .search_companion_history(&plan.companion_id, query, limit)
        .await?;
    if hits.is_empty() {
        return Ok(format!(
            "「{query}」に触れた過去の発言は見つかりませんでした。"
        ));
    }
    Ok(hits
        .into_iter()
        .map(|hit| format!("{} {}: {}", hit.created_at, hit.speaker_name, hit.text))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Sets or clears how long this companion stays quiet. Only a turn that answers
/// the person's own words may: a schedule or an observation must never decide on
/// its own that the proactive side stops.
async fn quiet(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    arguments: &Value,
) -> KernelResult<String> {
    let plan = context.plan;
    if !context.answering {
        return Err(KernelError::forbidden(
            "静かにする期限は、利用者本人の発言に答えるターンでだけ決められます。",
        ));
    }
    let now = Timestamp::now();
    if arguments
        .get("cancel")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        crate::resident::quiet::set(&inner.store, &plan.companion_id, None).await?;
        return Ok("静かにしておく期限を取り消しました。".to_owned());
    }
    let timezone = settings::load(&inner.settings).timezone;
    let until = match arguments.get("until").and_then(Value::as_str) {
        Some(until) => crate::resident::quiet::deadline(until, &timezone, now)?,
        None => crate::resident::quiet::default_deadline(now),
    };
    crate::resident::quiet::set(&inner.store, &plan.companion_id, Some(until)).await?;
    Ok(format!(
        "{} までは静かにしています。",
        crate::resident::quiet::show_in(&timezone, until)
    ))
}
