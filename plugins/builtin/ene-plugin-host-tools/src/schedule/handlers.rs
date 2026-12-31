//! The `schedule` tool and the `schedule.v1` action handlers: the head-pinned
//! tool's list, create and delete, the proactive self-schedule guardrails, and
//! the typed action requests the settings screen sends.

use std::sync::Arc;

use anyhow::anyhow;
use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::{
    ActionError, ScheduleDeleteRequest, ScheduleListResponse, ScheduleSaveRequest, schedule_actions,
};
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::{HostContext, PluginToolCall};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::storage::{delete_schedule, entries, load_schedule, load_schedules, save_schedule};
use super::{
    MAX_PROACTIVE_SCHEDULES, NewSchedule, PROACTIVE_HORIZON_SECONDS, PROACTIVE_TTL_SECONDS, RunAt,
    StoredSchedule, host_timezone, parse_run_at,
};
use crate::SCHEDULE_TOOL;

/// The arguments of the `schedule` tool.
///
/// There is no `proactive` flag: whether the schedule is the person's or the
/// companion's own follows from the turn that made the call.
#[derive(Clone, Debug, Deserialize)]
struct ScheduleToolArgs {
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    run_at: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    ttl_seconds: Option<u64>,
}

/// A tool answer that is not an error.
fn tool_ok(value: &impl Serialize) -> anyhow::Result<ToolCallOutput> {
    Ok(ToolCallOutput {
        text: serde_json::to_string(value)?,
        is_error: false,
        blob_ids: Vec::new(),
    })
}

/// A tool answer that tells the model its call was unusable.
fn tool_error(message: impl Into<String>) -> ToolCallOutput {
    ToolCallOutput {
        text: message.into(),
        is_error: true,
        blob_ids: Vec::new(),
    }
}

/// A typed `InvalidInput` failure as the `anyhow` error the callers answer with.
fn invalid(field: impl Into<String>, message: impl Into<String>) -> anyhow::Error {
    ActionError::invalid(field, message).into()
}

/// The tool's answer to a write: the stored entry, or a typed failure as a tool
/// error the model can act on. Any other failure is the host error it is.
fn tool_written(result: anyhow::Result<StoredSchedule>) -> anyhow::Result<ToolCallOutput> {
    match result {
        Ok(schedule) => tool_ok(&schedule.entry),
        Err(error) => match error.downcast_ref::<ActionError>() {
            Some(action_error) => Ok(tool_error(action_error.to_string())),
            None => Err(error),
        },
    }
}

/// Runs the head-pinned `schedule` tool for the calling companion: its
/// schedules only, bound to `call.companion_id`. A call without a companion is
/// refused, because this tool manages one companion's own schedules and nothing
/// host-wide.
pub async fn handle_tool_call(
    context: &Arc<dyn HostContext>,
    call: &PluginToolCall,
    gate: &Mutex<()>,
) -> anyhow::Result<ToolCallOutput> {
    if call.name != SCHEDULE_TOOL {
        return Err(anyhow!("unknown tool `{}`", call.name));
    }
    let Some(companion) = call.companion_id.clone() else {
        return Ok(tool_error(
            "the schedule tool needs the calling companion: it manages nothing host-wide",
        ));
    };
    let Ok(args) = serde_json::from_value::<ScheduleToolArgs>(call.arguments.clone()) else {
        return Ok(tool_error("invalid schedule arguments"));
    };
    match args.action.as_str() {
        "list" => tool_ok(&ScheduleListResponse {
            entries: entries(context, Some(&companion)).await?,
        }),
        "create" => tool_create(context, &companion, args, call.asked_by_person, gate).await,
        "delete" => tool_delete(context, &companion, args, call.asked_by_person).await,
        other => Ok(tool_error(format!(
            "unknown schedule action `{other}`; expected list, create or delete"
        ))),
    }
}

/// Why this turn may not change `existing`, if it may not: it belongs to another
/// companion, or it is the person's own and the turn is the companion's own.
fn refusal(
    existing: &StoredSchedule,
    companion: &CompanionId,
    asked_by_person: bool,
) -> Option<String> {
    let id = &existing.entry.id;
    if existing.entry.companion_id.as_ref() != Some(companion) {
        return Some(format!(
            "the schedule `{id}` belongs to another companion, so this companion never changes it"
        ));
    }
    (!asked_by_person && !existing.proactive).then(|| {
        format!(
            "the schedule `{id}` is the person's own, so only they or their own turn changes it"
        )
    })
}

/// The tool's `create`: binds the schedule to the calling companion, and refuses
/// to overwrite one that belongs to somebody else or, from the companion's own
/// turn, one the person set.
///
/// A call the person's own words started is their schedule, so nothing is
/// guarded. Any other call is a self-schedule of
/// [tasks](docs/features/tasks.md): one-shot, within 24 hours, at most three
/// active, with `gate` held across the count check and the save so two
/// concurrent creates cannot both find room for a third.
async fn tool_create(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: ScheduleToolArgs,
    asked_by_person: bool,
    gate: &Mutex<()>,
) -> anyhow::Result<ToolCallOutput> {
    let (Some(title), Some(run_at), Some(text)) = (args.title, args.run_at, args.text) else {
        return Ok(tool_error(
            "schedule create needs `title`, `run_at` and `text`",
        ));
    };
    if let Some(id) = args
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        && let Some(existing) = load_schedule(context, id).await?
        && let Some(refusal) = refusal(&existing, companion, asked_by_person)
    {
        return Ok(tool_error(refusal));
    }
    let new = NewSchedule {
        id: args.id,
        title,
        run_at,
        text,
        ttl_seconds: args.ttl_seconds,
        enabled: true,
        companion_id: Some(companion.clone()),
        proactive: !asked_by_person,
    };
    let now = Timestamp::now();
    if asked_by_person {
        return tool_written(save_schedule(context, new, now).await);
    }
    let _held = gate.lock().await;
    if let Err(error) = check_self_schedule(context, &new, now).await {
        return tool_written(Err(error));
    }
    tool_written(save_schedule(context, new, now).await)
}

/// The guardrails every schedule the companion makes for itself is held to:
/// one-shot only, firing within 24 hours, and at most
/// [`MAX_PROACTIVE_SCHEDULES`] active per companion.
async fn check_self_schedule(
    context: &Arc<dyn HostContext>,
    new: &NewSchedule,
    now: Timestamp,
) -> anyhow::Result<()> {
    let timezone = host_timezone(context).await?;
    let RunAt::OneShot(fire_at) = parse_run_at(&new.run_at, &timezone)? else {
        return Err(invalid(
            "run_at",
            "a self-schedule must be one-shot: a repeating one needs the person's own words, which make it theirs",
        ));
    };
    let ahead = fire_at.duration_since(now);
    if ahead <= SignedDuration::ZERO {
        return Err(invalid("run_at", "a self-schedule must fire in the future"));
    }
    if ahead > SignedDuration::from_secs(PROACTIVE_HORIZON_SECONDS) {
        return Err(invalid(
            "run_at",
            "a self-schedule must fire within 24 hours; ask the person for anything further ahead",
        ));
    }
    if new
        .ttl_seconds
        .is_some_and(|ttl| ttl > PROACTIVE_TTL_SECONDS)
    {
        return Err(invalid(
            "ttl_seconds",
            "a self-schedule stays deliverable for at most 24 hours",
        ));
    }
    let id = new
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or_default();
    let active = load_schedules(context)
        .await?
        .iter()
        .filter(|old| {
            old.proactive
                && old.entry.enabled
                && old.entry.companion_id == new.companion_id
                && old.entry.id != id
        })
        .count();
    if active >= MAX_PROACTIVE_SCHEDULES {
        return Err(ActionError::invalid_input(format!(
            "at most {MAX_PROACTIVE_SCHEDULES} active self-schedules per companion: cancel one before adding another"
        ))
        .into());
    }
    Ok(())
}

/// The tool's `delete`: one of the calling companion's schedules, and a missing
/// one is reported rather than silently ignored.
///
/// A turn the person's own words started may cancel any of that companion's
/// schedules; the companion's own turn only the ones it made itself, so it never
/// quietly removes a schedule the person set.
async fn tool_delete(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: ScheduleToolArgs,
    asked_by_person: bool,
) -> anyhow::Result<ToolCallOutput> {
    let Some(id) = args.id else {
        return Ok(tool_error("schedule delete needs `id`"));
    };
    let Some(schedule) = load_schedule(context, &id).await? else {
        return Ok(tool_error(format!("no schedule `{id}` for this companion")));
    };
    if let Some(refusal) = refusal(&schedule, companion, asked_by_person) {
        return Ok(tool_error(refusal));
    }
    delete_schedule(context, &id).await?;
    tool_ok(&json!({ "deleted": id }))
}

/// The optional filter of `schedule.list`.
#[derive(Clone, Debug, Default, Deserialize)]
struct ScheduleListParams {
    #[serde(default)]
    companion_id: Option<CompanionId>,
}

/// Runs one `schedule.v1` action against the plugin's storage.
pub async fn invoke_action(
    context: &Arc<dyn HostContext>,
    action: &str,
    params: Value,
) -> anyhow::Result<Value> {
    match action {
        schedule_actions::LIST => {
            let filter: ScheduleListParams = if params.is_null() {
                ScheduleListParams::default()
            } else {
                serde_json::from_value(params).map_err(|error| {
                    ActionError::invalid_input(format!("invalid schedule.list params: {error}"))
                })?
            };
            let listed = ScheduleListResponse {
                entries: entries(context, filter.companion_id.as_ref()).await?,
            };
            Ok(serde_json::to_value(listed)?)
        }
        schedule_actions::SAVE => {
            let request: ScheduleSaveRequest = serde_json::from_value(params).map_err(|error| {
                ActionError::invalid_input(format!("invalid schedule.save params: {error}"))
            })?;
            let existing = match request.id.as_deref() {
                Some(id) => load_schedule(context, id).await?,
                None => None,
            };
            let new = NewSchedule {
                id: request.id,
                title: request.title,
                run_at: request.run_at,
                text: request.text,
                ttl_seconds: request.ttl_seconds,
                enabled: request.enabled,
                // An absent companion keeps the binding the record holds.
                companion_id: request.companion_id.clone().or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|old| old.entry.companion_id.clone())
                }),
                proactive: existing.as_ref().is_some_and(|old| old.proactive),
            };
            let saved = save_schedule(context, new, Timestamp::now()).await?;
            Ok(serde_json::to_value(&saved.entry)?)
        }
        schedule_actions::DELETE => {
            let request: ScheduleDeleteRequest =
                serde_json::from_value(params).map_err(|error| {
                    ActionError::invalid_input(format!("invalid schedule.delete params: {error}"))
                })?;
            delete_schedule(context, &request.id).await?;
            Ok(Value::Null)
        }
        other => Err(ActionError::not_found(format!("unknown action `{other}`")).into()),
    }
}
