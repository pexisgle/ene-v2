//! The KV persistence of schedules: one record per schedule under
//! `schedule/{id}`, loaded whole or listed, and moved only by a compare-and-set
//! so a concurrent edit by the person is never overwritten.

use std::sync::Arc;

use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::{ActionError, ScheduleEntry};
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::HostContext;
use jiff::Timestamp;
use serde_json::Value;
use tracing::warn;

use super::{
    NewSchedule, RunAt, STORAGE_PREFIX, StoredSchedule, host_timezone, next_occurrence,
    parse_run_at,
};

/// The storage key of one schedule.
fn storage_key(id: &str) -> String {
    format!("{STORAGE_PREFIX}{id}")
}

/// One stored record together with the exact value the host holds, so a move can
/// be written only when the person has not changed it meanwhile.
pub(crate) async fn load(
    context: &Arc<dyn HostContext>,
    key: &str,
) -> anyhow::Result<Option<(Value, StoredSchedule)>> {
    let Some(raw) = context.storage_get(key).await? else {
        return Ok(None);
    };
    match serde_json::from_value::<StoredSchedule>(raw.clone()) {
        Ok(schedule) => Ok(Some((raw, schedule))),
        Err(error) => {
            warn!(%key, %error, "skipping a schedule record that no longer decodes");
            Ok(None)
        }
    }
}

/// One schedule by id.
pub(crate) async fn load_schedule(
    context: &Arc<dyn HostContext>,
    id: &str,
) -> anyhow::Result<Option<StoredSchedule>> {
    let key = storage_key(id);
    Ok(load(context, &key).await?.map(|(_, schedule)| schedule))
}

/// Every stored schedule, skipping a record that no longer decodes.
pub(crate) async fn load_schedules(
    context: &Arc<dyn HostContext>,
) -> anyhow::Result<Vec<StoredSchedule>> {
    let mut schedules = Vec::new();
    for key in context.storage_list(Some(STORAGE_PREFIX)).await? {
        if let Some((_, schedule)) = load(context, &key).await? {
            schedules.push(schedule);
        }
    }
    Ok(schedules)
}

/// The listed entries, sorted by the instant `created_at` names — so `…:00.5Z`
/// sorts after `…:00Z` — then by id, and filtered to `companion` when given.
pub(crate) async fn entries(
    context: &Arc<dyn HostContext>,
    companion: Option<&CompanionId>,
) -> anyhow::Result<Vec<ScheduleEntry>> {
    let mut schedules: Vec<StoredSchedule> = load_schedules(context)
        .await?
        .into_iter()
        .filter(|schedule| {
            companion
                .is_none_or(|companion| schedule.entry.companion_id.as_ref() == Some(companion))
        })
        .collect();
    schedules.sort_by_cached_key(|schedule| {
        (
            schedule.entry.created_at.parse::<Timestamp>().ok(),
            schedule.entry.id.clone(),
        )
    });
    Ok(schedules
        .into_iter()
        .map(|schedule| schedule.entry)
        .collect())
}

/// Deletes one schedule; deleting a missing id succeeds.
pub(crate) async fn delete_schedule(
    context: &Arc<dyn HostContext>,
    id: &str,
) -> anyhow::Result<()> {
    context.storage_delete(&storage_key(id)).await
}

/// Deletes every schedule bound to one companion, so a companion the person
/// deleted is never asked again.
pub(crate) async fn delete_for_companion(
    context: &Arc<dyn HostContext>,
    companion_id: &CompanionId,
) -> anyhow::Result<usize> {
    let mut deleted = 0;
    for schedule in load_schedules(context).await? {
        if schedule.entry.companion_id.as_ref() == Some(companion_id) {
            delete_schedule(context, &schedule.entry.id).await?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Writes `new` over the record the host still holds as `expected`, or deletes it
/// when `new` is `None`, and answers whether it applied. A record the person
/// changed meanwhile keeps their change.
pub(crate) async fn replace(
    context: &Arc<dyn HostContext>,
    key: &str,
    expected: &Value,
    new: Option<&StoredSchedule>,
) -> anyhow::Result<bool> {
    let value = match new {
        Some(schedule) => Some(serde_json::to_value(schedule)?),
        None => None,
    };
    context
        .storage_compare_and_set(key, Some(expected.clone()), value, DataClass::Settings)
        .await
}

/// Validates and stores one schedule, computing its next firing in the host's
/// timezone. The proactive guardrails are the `schedule` tool's job: a save over
/// the settings screen is the person's direct control.
pub async fn save_schedule(
    context: &Arc<dyn HostContext>,
    new: NewSchedule,
    now: Timestamp,
) -> anyhow::Result<StoredSchedule> {
    let title = new.title.trim();
    if title.is_empty() {
        return Err(ActionError::invalid("title", "must not be empty").into());
    }
    if new.text.trim().is_empty() {
        return Err(ActionError::invalid("text", "must not be empty").into());
    }
    let timezone = host_timezone(context).await?;
    let run_at = parse_run_at(&new.run_at, &timezone)?;
    let id = match new.id.as_deref().map(str::trim) {
        Some("") | None => uuid::Uuid::new_v4().simple().to_string(),
        Some(id) => {
            ene_domain::id::validate_slug(id)
                .map_err(|error| ActionError::invalid("id", error.to_string()))?;
            id.to_owned()
        }
    };
    let existing = load_schedule(context, &id).await?;
    // A cron that never fires is refused here, so the person hears about it
    // while saving instead of never hearing it ring. A one-shot keeps its own
    // instant, and a past one stays deliverable within its window.
    let next_run_at = match &run_at {
        RunAt::OneShot(instant) => *instant,
        RunAt::Cron(cron) => next_occurrence(cron, now, &timezone)?,
    };
    let schedule = StoredSchedule {
        entry: ScheduleEntry {
            id: id.clone(),
            title: title.to_owned(),
            run_at: new.run_at.trim().to_owned(),
            text: new.text,
            ttl_seconds: new.ttl_seconds,
            enabled: new.enabled,
            created_at: existing
                .as_ref()
                .map_or_else(|| now.to_string(), |old| old.entry.created_at.clone()),
            // The listed entry carries the binding the stored record holds.
            companion_id: new.companion_id,
        },
        proactive: new.proactive,
        next_run_at: Some(next_run_at),
    };
    context
        .storage_set(
            &storage_key(&id),
            serde_json::to_value(&schedule)?,
            DataClass::Settings,
        )
        .await?;
    Ok(schedule)
}
