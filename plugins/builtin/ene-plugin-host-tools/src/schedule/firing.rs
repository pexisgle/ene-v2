//! The due pass: which firing is deliverable inside its window, the `schedule.due`
//! stimulus one firing emits, and the compare-and-set that moves a fired record
//! on — a cron to its next occurrence, a spent one-shot away.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ene_domain::safety::{Stimulus, StimulusKind};
use ene_domain::types::Urgency;
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::host::HostContext;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use tracing::warn;

use super::storage::{load, load_schedules, replace};
use super::{
    PROACTIVE_TTL_SECONDS, RETRY, RunAt, STORAGE_PREFIX, StoredSchedule, host_timezone,
    next_occurrence, parse_run_at,
};

/// How long one firing stays deliverable: the schedule's own `ttl`, or 24 hours
/// for the companion's own. A person's schedule that names none answers `None`,
/// so its firing is delivered whenever the host comes back.
fn delivery_window(schedule: &StoredSchedule) -> Option<i64> {
    let seconds = schedule
        .entry
        .ttl_seconds
        .or(schedule.proactive.then_some(PROACTIVE_TTL_SECONDS))?;
    Some(i64::try_from(seconds).unwrap_or(i64::MAX))
}

/// Whether a firing is too old to deliver by `now`.
fn expired(schedule: &StoredSchedule, occurrence: Timestamp, now: Timestamp) -> bool {
    delivery_window(schedule)
        .is_some_and(|window| now.duration_since(occurrence) > SignedDuration::from_secs(window))
}

/// The record a due firing leaves: a cron moves to its next occurrence after
/// `now`, and a spent one-shot is deleted.
fn moved_on(
    run_at: &RunAt,
    schedule: &StoredSchedule,
    now: Timestamp,
    timezone: &TimeZone,
) -> Result<Option<StoredSchedule>, ActionError> {
    let RunAt::Cron(cron) = run_at else {
        return Ok(None);
    };
    let mut moved = schedule.clone();
    moved.next_run_at = Some(next_occurrence(cron, now, timezone)?);
    Ok(Some(moved))
}

/// The occurrence a due schedule delivers: a one-shot's own instant, or the
/// latest cron occurrence at or before `now`, so several missed ones collapse
/// into a single firing for the most recent time.
fn delivered_occurrence(
    run_at: &RunAt,
    due: Timestamp,
    now: Timestamp,
    timezone: &TimeZone,
) -> Timestamp {
    match run_at {
        RunAt::OneShot(_) => due,
        RunAt::Cron(cron) => cron
            .find_previous_occurrence(&now.to_zoned_datetime(timezone.clone()), true)
            .map_or(due, |zoned| zoned.timestamp()),
    }
}

/// Emits the `schedule.due` stimulus of one firing. Its id names the occurrence,
/// so the host drops the second copy of a retried firing.
async fn emit(
    context: &Arc<dyn HostContext>,
    schedule: &StoredSchedule,
    occurrence: Timestamp,
) -> anyhow::Result<()> {
    let mut metadata = BTreeMap::from([
        (
            "label".to_owned(),
            json!(format!("予定：{}", schedule.entry.title)),
        ),
        ("schedule_id".to_owned(), json!(schedule.entry.id)),
    ]);
    if schedule.proactive {
        // The host reads this key to tell the companion's own firing from the
        // person's; it is absent on every other schedule.
        metadata.insert("proactive".to_owned(), json!(true));
    }
    let stimulus = Stimulus {
        id: format!("sched:{}:{occurrence}", schedule.entry.id),
        kind: StimulusKind::ScheduleDue,
        urgency: Urgency::Queue,
        source_client_id: None,
        target_companion_id: schedule.entry.companion_id.clone(),
        text: Some(schedule.entry.text.clone()),
        attachments: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        expires_at: delivery_window(schedule)
            .and_then(|window| {
                occurrence
                    .checked_add(SignedDuration::from_secs(window))
                    .ok()
            })
            .map(|instant| instant.to_string()),
        metadata,
    };
    context.emit_stimulus(stimulus).await
}

/// Fires one stored schedule if it is due, answering whether a stimulus was
/// emitted. Anything that fails leaves the record alone, so the ticker retries
/// it at its next re-check instead of spinning.
async fn fire_one(
    context: &Arc<dyn HostContext>,
    key: &str,
    now: Timestamp,
    timezone: &TimeZone,
) -> anyhow::Result<bool> {
    let Some((raw, schedule)) = load(context, key).await? else {
        return Ok(false);
    };
    let due = schedule
        .next_run_at
        .filter(|at| schedule.entry.enabled && *at <= now);
    let Some(due) = due else {
        return Ok(false);
    };
    let Ok(run_at) = parse_run_at(&schedule.entry.run_at, timezone) else {
        warn!(id = %schedule.entry.id, "a schedule whose run_at does not parse is left alone");
        return Ok(false);
    };
    let Ok(next) = moved_on(&run_at, &schedule, now, timezone) else {
        warn!(id = %schedule.entry.id, "a schedule that never fires again is left alone");
        return Ok(false);
    };
    let occurrence = delivered_occurrence(&run_at, due, now, timezone);
    let emitted = if expired(&schedule, occurrence, now) {
        // Too late to be worth delivering, but the record still moves on.
        false
    } else {
        match emit(context, &schedule, occurrence).await {
            Ok(()) => true,
            Err(error) => {
                warn!(id = %schedule.entry.id, %error, "a schedule firing could not be emitted");
                return Ok(false);
            }
        }
    };
    replace(context, key, &raw, next.as_ref()).await?;
    Ok(emitted)
}

/// Fires every schedule due by `now`, one at a time: a schedule that fails never
/// stops the others. Returns how many stimuli were emitted.
pub async fn check_due_at(context: &Arc<dyn HostContext>, now: Timestamp) -> anyhow::Result<usize> {
    let timezone = host_timezone(context).await?;
    let mut fired = 0;
    for key in context.storage_list(Some(STORAGE_PREFIX)).await? {
        match fire_one(context, &key, now, &timezone).await {
            Ok(delivered) => fired += usize::from(delivered),
            Err(error) => warn!(%key, %error, "a due schedule could not be processed"),
        }
    }
    Ok(fired)
}

/// How long until the earliest due firing; `None` when nothing is pending. One
/// that is overdue could not be delivered just now, so it waits [`RETRY`] and
/// holds up no other schedule.
pub async fn next_wake_in(
    context: &Arc<dyn HostContext>,
    now: Timestamp,
) -> anyhow::Result<Option<Duration>> {
    let mut earliest: Option<Duration> = None;
    for schedule in load_schedules(context).await? {
        let Some(due) = schedule.next_run_at.filter(|_| schedule.entry.enabled) else {
            continue;
        };
        let remaining = if due > now {
            due.duration_since(now).unsigned_abs()
        } else {
            RETRY
        };
        earliest = Some(earliest.map_or(remaining, |held| held.min(remaining)));
    }
    Ok(earliest)
}
