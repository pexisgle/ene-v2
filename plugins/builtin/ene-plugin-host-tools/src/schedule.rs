//! Schedules (`schedule.v1`): storage in the plugin's namespaced KV, `run_at`
//! parsing (a one-shot instant or a repeating 5-field cron in the host's IANA
//! timezone), the proactive self-schedule guardrails, and the due pass that
//! turns a due schedule into a `schedule.due` stimulus.
//!
//! Everything is stored under `schedule/{id}` as `DataClass::Settings`, so a
//! history erase keeps the person's schedules.
//!
//! Firing needs no claim: the plugin's single ticker is the only firer and the
//! host's inbox ignores a stimulus id it already holds. So a due schedule emits
//! `sched:{id}:{occurrence}` and only then moves its record on — a cron to its
//! next occurrence after now, a one-shot away. A failed emit leaves the record
//! untouched, so the next tick retries the same id; and because the move is a
//! compare-and-set, a schedule the person edited or deleted meanwhile keeps
//! their change.

mod firing;
mod handlers;
mod storage;

pub use firing::{check_due_at, next_wake_in};
pub use handlers::{handle_tool_call, invoke_action};
pub(crate) use storage::delete_for_companion;
pub use storage::save_schedule;

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use croner::Cron;
use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::{ActionError, ScheduleEntry};
use ene_plugin_abi::host::HostContext;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

/// The KV key prefix every schedule is stored under.
pub const STORAGE_PREFIX: &str = "schedule/";

/// The most active proactive self-schedules one companion may hold at once.
pub const MAX_PROACTIVE_SCHEDULES: usize = 3;

/// The horizon a proactive self-schedule must fire within, in seconds.
pub const PROACTIVE_HORIZON_SECONDS: i64 = 24 * 60 * 60;

/// The delivery window of a proactive self-schedule: 24 hours is the most it may
/// name and the one it gets when it names none.
pub const PROACTIVE_TTL_SECONDS: u64 = 24 * 60 * 60;

/// How long a due schedule that could not be delivered waits for its next try.
const RETRY: Duration = Duration::from_secs(30);

/// One schedule as stored: the listed entry plus the two facts only the ticker
/// reads. A record an earlier version wrote still decodes; unknown fields go.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredSchedule {
    #[serde(flatten)]
    pub entry: ScheduleEntry,
    /// Whether the companion scheduled it for itself, so the guardrails apply.
    #[serde(default)]
    pub proactive: bool,
    /// The next firing; absent for a schedule that is disabled or spent.
    #[serde(default)]
    pub next_run_at: Option<Timestamp>,
}

/// What creating or overwriting one schedule takes.
#[derive(Clone, Debug)]
pub struct NewSchedule {
    /// The id to write; absent or empty mints a new one.
    pub id: Option<String>,
    pub title: String,
    pub run_at: String,
    pub text: String,
    pub ttl_seconds: Option<u64>,
    pub enabled: bool,
    pub companion_id: Option<CompanionId>,
    pub proactive: bool,
}

/// A parsed `run_at`: one instant, or a repeating cron.
#[derive(Clone, Debug)]
pub(crate) enum RunAt {
    OneShot(Timestamp),
    Cron(Box<Cron>),
}

/// Parses `run_at` as an RFC 3339 instant, a local `YYYY-MM-DDTHH:MM(:SS)`
/// datetime read in `timezone`, or a repeating 5-field cron expression.
pub(crate) fn parse_run_at(run_at: &str, timezone: &TimeZone) -> Result<RunAt, ActionError> {
    let text = run_at.trim();
    if text.is_empty() {
        return Err(ActionError::invalid("run_at", "must not be empty"));
    }
    if let Ok(instant) = Timestamp::from_str(text) {
        return Ok(RunAt::OneShot(instant));
    }
    if let Ok(civil) = jiff::civil::DateTime::from_str(text) {
        let zoned = timezone
            .to_ambiguous_zoned_datetime(civil)
            .compatible()
            .map_err(|error| {
                ActionError::invalid(
                    "run_at",
                    format!("{text} is not a valid local datetime: {error}"),
                )
            })?;
        return Ok(RunAt::OneShot(zoned.timestamp()));
    }
    if text.split_whitespace().count() == 5
        && let Ok(cron) = Cron::from_str(text)
    {
        return Ok(RunAt::Cron(Box::new(cron)));
    }
    Err(ActionError::invalid(
        "run_at",
        format!("{text} is neither an ISO 8601 datetime nor a 5-field cron expression"),
    ))
}

/// The next firing of `cron` strictly after `after`, in `timezone`.
pub(crate) fn next_occurrence(
    cron: &Cron,
    after: Timestamp,
    timezone: &TimeZone,
) -> Result<Timestamp, ActionError> {
    cron.find_next_occurrence(&after.to_zoned_datetime(timezone.clone()), false)
        .map(|zoned| zoned.timestamp())
        .map_err(|error| {
            ActionError::invalid(
                "run_at",
                format!("the cron expression never fires in this timezone: {error}"),
            )
        })
}

/// The host's IANA timezone.
pub(crate) async fn host_timezone(context: &Arc<dyn HostContext>) -> anyhow::Result<TimeZone> {
    let name = context.host_timezone().await?;
    TimeZone::get(&name)
        .map_err(|error| anyhow!("the host timezone {name} is not a known IANA zone: {error}"))
}
