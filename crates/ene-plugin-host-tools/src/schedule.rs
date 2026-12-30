//! Schedules (`schedule.v1`): storage in the plugin's namespaced KV, `run_at`
//! parsing (a one-shot instant or a repeating 5-field cron in the host's IANA
//! timezone), the proactive self-schedule guardrails, and the due-firing pass
//! that turns a due schedule into a `schedule.due` stimulus.
//!
//! Everything is stored under `schedule/{id}` with `DataClass::Settings`, so a
//! history erase keeps the person's schedules ([plugins](docs/design/plugins.md)
//! 4).
//!
//! A firing is claimed before it is emitted: the record is moved, with
//! `storage_compare_and_set`, into the state the claim decides — a one-shot is
//! on its way out, a repeating one already holds its next occurrence — and the
//! claim carries the firing in [`StoredSchedule::inflight`], so a crash between
//! the claim and the emit resumes instead of losing the firing. A schedule the
//! person deleted or edited while it was firing therefore stays deleted or
//! edited. A failed emit is put back for a later try on a doubling delay, and
//! dropped once the schedule's delivery window has passed, so no firing is
//! retried forever.
//!
//! Every schedule the companion sets for itself through the `schedule` tool is
//! `proactive` and is held to the guardrails of
//! [tasks](docs/features/tasks.md): one-shot, within 24 hours, at most three
//! active per companion. A schedule the person asked for in the same tool is
//! theirs: repeating, further ahead and any number.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use croner::Cron;
use ene_domain::id::CompanionId;
use ene_domain::safety::{Stimulus, StimulusKind};
use ene_domain::types::Urgency;
use ene_plugin_abi::actions::{
    ActionError, ScheduleDeleteRequest, ScheduleEntry, ScheduleListResponse, ScheduleSaveRequest,
    schedule_actions,
};
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::{HostContext, PluginToolCall};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::warn;

use crate::SCHEDULE_TOOL;

/// The KV key prefix every schedule is stored under.
pub const STORAGE_PREFIX: &str = "schedule/";

/// The most active proactive self-schedules one companion may hold at once.
pub const MAX_PROACTIVE_SCHEDULES: usize = 3;

/// The horizon a proactive self-schedule must fire within, in seconds.
pub const PROACTIVE_HORIZON_SECONDS: i64 = 24 * 60 * 60;

/// The longest a firing of a proactive self-schedule stays deliverable: the
/// same 24 hours, so a missed firing cannot outlive the horizon it was made
/// under.
pub const MAX_PROACTIVE_TTL_SECONDS: u64 = 24 * 60 * 60;

/// The delivery window of a proactive self-schedule that names none, so its
/// stimulus still carries an expiry instead of becoming deliverable forever.
pub const DEFAULT_PROACTIVE_TTL_SECONDS: u64 = MAX_PROACTIVE_TTL_SECONDS;

/// The first delay before a failed emit is retried, in seconds.
pub const RETRY_DELAY_SECONDS: i64 = 30;

/// The longest a failed emit waits before its next try, in seconds.
pub const MAX_RETRY_DELAY_SECONDS: i64 = 30 * 60;

/// How often one record is re-read and claimed again within a single pass
/// before the pass leaves it for the next tick.
const CLAIM_ATTEMPTS: usize = 4;

/// One scheduled firing that has been claimed and not yet delivered.
///
/// The record holds it from the moment of the claim until the emit either
/// succeeded or was dropped, so a crash in between resumes here rather than
/// losing the firing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InflightFiring {
    /// The occurrence being delivered, as an RFC 3339 UTC instant.
    pub scheduled_at: String,
    /// When to try the emit again after a failed one; absent while the first
    /// attempt runs, which is the state a crash leaves behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<String>,
    /// How many emits have failed, so the retry delay doubles.
    #[serde(default)]
    pub attempts: u32,
}

/// One schedule as stored: the public [`ScheduleEntry`] plus what the ticker
/// needs — the kind, the proactive flag, the firing cursors and the firing that
/// has been claimed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredSchedule {
    #[serde(flatten)]
    pub entry: ScheduleEntry,
    /// Whether `run_at` is a one-shot instant rather than a repeating cron.
    #[serde(default)]
    pub is_one_shot: bool,
    /// Whether the companion scheduled it for itself (guardrailed).
    #[serde(default)]
    pub proactive: bool,
    /// The next firing, as an RFC 3339 UTC instant.
    #[serde(default)]
    pub next_run_at: Option<String>,
    /// The last firing that was delivered, as an RFC 3339 UTC instant.
    #[serde(default)]
    pub last_fired_at: Option<String>,
    /// The firing this record has claimed and not yet delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inflight: Option<InflightFiring>,
}

/// A parsed `run_at`: a one-shot instant or a repeating 5-field cron.
#[derive(Clone, Debug)]
pub enum RunAt {
    /// A single firing at this instant.
    OneShot(Timestamp),
    /// A repeating firing, evaluated in the host's timezone.
    Cron(Box<Cron>),
}

impl RunAt {
    /// Whether this is a one-shot instant rather than a repeating cron.
    pub fn is_one_shot(&self) -> bool {
        matches!(self, Self::OneShot(_))
    }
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

/// Parses `run_at` as a one-shot RFC 3339 instant, a local
/// `YYYY-MM-DDTHH:MM(:SS)` datetime interpreted in `timezone`, or a repeating
/// 5-field cron expression.
pub fn parse_run_at(run_at: &str, timezone: &TimeZone) -> Result<RunAt, ActionError> {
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

/// The next firing of `run_at` strictly after `after`, in `timezone`. A
/// one-shot answers its own instant while it is still ahead, else `None`.
pub fn next_occurrence_after(
    run_at: &RunAt,
    after: Timestamp,
    timezone: &TimeZone,
) -> Result<Option<Timestamp>, ActionError> {
    match run_at {
        RunAt::OneShot(instant) => Ok((*instant > after).then_some(*instant)),
        RunAt::Cron(cron) => {
            let zoned = after.to_zoned_datetime(timezone.clone());
            let next = cron.find_next_occurrence(&zoned, false).map_err(|error| {
                ActionError::invalid(
                    "run_at",
                    format!(
                        "the cron expression never fires, so no next occurrence follows: {error}"
                    ),
                )
            })?;
            Ok(Some(next.timestamp()))
        }
    }
}

/// The latest occurrence of `run_at` at or before `now`, so several missed
/// occurrences of a repeating schedule collapse into one firing for the most
/// recent time instead of a stale one. A one-shot answers its own instant while
/// `now` has reached it.
pub fn latest_occurrence_at_or_before(
    run_at: &RunAt,
    now: Timestamp,
    timezone: &TimeZone,
) -> Result<Option<Timestamp>, ActionError> {
    match run_at {
        RunAt::OneShot(instant) => Ok((*instant <= now).then_some(*instant)),
        RunAt::Cron(cron) => {
            let zoned = now.to_zoned_datetime(timezone.clone());
            let previous = cron
                .find_previous_occurrence(&zoned, true)
                .map_err(|error| {
                    ActionError::invalid(
                        "run_at",
                        format!("the cron expression has no occurrence at or before now: {error}"),
                    )
                })?;
            Ok(Some(previous.timestamp()))
        }
    }
}

/// The host's IANA timezone as a [`TimeZone`].
pub async fn host_timezone(context: &Arc<dyn HostContext>) -> anyhow::Result<TimeZone> {
    let name = context.host_timezone().await?;
    TimeZone::get(&name)
        .map_err(|error| anyhow!("the host timezone {name} is not a known IANA zone: {error}"))
}

/// The storage key of one schedule.
fn storage_key(id: &str) -> String {
    format!("{STORAGE_PREFIX}{id}")
}

/// Loads every stored schedule, skipping a record that no longer decodes.
pub async fn load_schedules(context: &Arc<dyn HostContext>) -> anyhow::Result<Vec<StoredSchedule>> {
    let keys = context.storage_list(Some(STORAGE_PREFIX)).await?;
    let mut schedules = Vec::new();
    for key in keys {
        let Some(value) = context.storage_get(&key).await? else {
            continue;
        };
        match serde_json::from_value::<StoredSchedule>(value) {
            Ok(schedule) => schedules.push(schedule),
            Err(error) => {
                warn!(%key, %error, "skipping a schedule record that no longer decodes");
            }
        }
    }
    Ok(schedules)
}

/// Loads one schedule by id.
pub async fn load_schedule(
    context: &Arc<dyn HostContext>,
    id: &str,
) -> anyhow::Result<Option<StoredSchedule>> {
    let Some(value) = context.storage_get(&storage_key(id)).await? else {
        return Ok(None);
    };
    let schedule = serde_json::from_value(value)
        .map_err(|error| anyhow!("schedule {id} no longer decodes: {error}"))?;
    Ok(Some(schedule))
}

/// Reads one schedule together with the exact value the host holds, so a change
/// can be written back only if nobody else wrote first.
async fn load_with_raw(
    context: &Arc<dyn HostContext>,
    id: &str,
) -> anyhow::Result<Option<(Value, StoredSchedule)>> {
    let Some(raw) = context.storage_get(&storage_key(id)).await? else {
        return Ok(None);
    };
    match serde_json::from_value::<StoredSchedule>(raw.clone()) {
        Ok(schedule) => Ok(Some((raw, schedule))),
        Err(error) => {
            warn!(id, %error, "skipping a schedule record that no longer decodes");
            Ok(None)
        }
    }
}

/// Writes `new` over the record the host still holds as `expected`, or deletes
/// it when `new` is `None`, and answers whether it applied.
///
/// A record the person edited or deleted meanwhile keeps their change: this is
/// the only write a firing makes, so nothing it read earlier comes back.
async fn replace(
    context: &Arc<dyn HostContext>,
    id: &str,
    expected: &Value,
    new: Option<&StoredSchedule>,
) -> anyhow::Result<bool> {
    let value = match new {
        Some(schedule) => Some(serde_json::to_value(schedule)?),
        None => None,
    };
    context
        .storage_compare_and_set(
            &storage_key(id),
            Some(expected.clone()),
            value,
            DataClass::Settings,
        )
        .await
}

/// Stores one schedule as settings-class data, so a history erase keeps it.
async fn store_schedule(
    context: &Arc<dyn HostContext>,
    schedule: &StoredSchedule,
) -> anyhow::Result<()> {
    let value = serde_json::to_value(schedule)?;
    context
        .storage_set(&storage_key(&schedule.entry.id), value, DataClass::Settings)
        .await
}

/// Every schedule, sorted by `created_at` as the instant it is — so
/// `…:00.5Z` sorts after `…:00Z` — then `id` ascending. A record whose
/// `created_at` no longer parses falls back to comparing the text.
pub async fn list_schedules(context: &Arc<dyn HostContext>) -> anyhow::Result<Vec<StoredSchedule>> {
    let mut schedules = load_schedules(context).await?;
    schedules.sort_by(|a, b| {
        match (
            Timestamp::from_str(&a.entry.created_at),
            Timestamp::from_str(&b.entry.created_at),
        ) {
            (Ok(left), Ok(right)) => left.cmp(&right),
            _ => a.entry.created_at.cmp(&b.entry.created_at),
        }
        .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    Ok(schedules)
}

/// Deletes one schedule; deleting a missing id succeeds.
pub async fn delete_schedule(context: &Arc<dyn HostContext>, id: &str) -> anyhow::Result<()> {
    context.storage_delete(&storage_key(id)).await
}

/// Deletes every schedule bound to one companion, a claimed firing included,
/// so a companion the person deleted is never asked again.
pub async fn delete_for_companion(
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

/// Validates and stores one schedule, computing its next firing in the host's
/// timezone. The proactive self-schedule guardrails are enforced by the
/// `schedule` tool at creation ([`handle_tool_call`]), not here: the settings
/// screen's `schedule.save` is the person's direct control, and only it may
/// create a repeating, longer or unbounded schedule.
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
    let next_run_at = initial_next_run_at(&run_at, now, &timezone)?;
    let created_at = existing
        .as_ref()
        .map_or_else(|| now.to_string(), |old| old.entry.created_at.clone());
    let schedule = StoredSchedule {
        entry: ScheduleEntry {
            id,
            title: title.to_owned(),
            run_at: new.run_at.trim().to_owned(),
            text: new.text,
            ttl_seconds: new.ttl_seconds,
            enabled: new.enabled,
            created_at,
            // The entry the settings screen lists carries the binding the
            // stored record holds, so a companion's own schedule names it.
            companion_id: new.companion_id,
        },
        is_one_shot: run_at.is_one_shot(),
        proactive: new.proactive,
        next_run_at,
        last_fired_at: existing.and_then(|old| old.last_fired_at),
        // A save replaces the record, so a firing that was in progress before
        // is forgotten instead of being resumed against the new schedule.
        inflight: None,
    };
    store_schedule(context, &schedule).await?;
    Ok(schedule)
}

/// The first `next_run_at` of a freshly saved schedule: a one-shot keeps its
/// own instant (a past one stays deliverable within its TTL), a cron takes its
/// next occurrence after `now`.
///
/// A cron that never fires — an impossible date, or a wall clock a timezone's
/// transition skips — is refused here rather than stored, so the person learns
/// about it while saving instead of never hearing it ring.
fn initial_next_run_at(
    run_at: &RunAt,
    now: Timestamp,
    timezone: &TimeZone,
) -> anyhow::Result<Option<String>> {
    match run_at {
        RunAt::OneShot(instant) => Ok(Some(instant.to_string())),
        RunAt::Cron(_) => match next_occurrence_after(run_at, now, timezone)? {
            Some(next) if next > now => Ok(Some(next.to_string())),
            _ => Err(ActionError::invalid(
                "run_at",
                "the cron expression never fires in this timezone: check its day, month and hour fields",
            )
            .into()),
        },
    }
}

/// The proactive self-schedule guardrails of [tasks](docs/features/tasks.md),
/// enforced on every schedule the `schedule` tool creates for the companion
/// itself: one-shot only, firing within 24 hours, at most
/// [`MAX_PROACTIVE_SCHEDULES`] active per companion.
///
/// The caller holds the create gate across this check and the save, so two
/// concurrent creates cannot both find room for a third.
async fn check_tool_schedule(
    context: &Arc<dyn HostContext>,
    new: &NewSchedule,
    now: Timestamp,
) -> anyhow::Result<()> {
    let timezone = host_timezone(context).await?;
    let run_at = parse_run_at(&new.run_at, &timezone)?;
    let id = new
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("");
    check_proactive_guardrails(context, new, &run_at, id, now).await
}

/// The proactive self-schedule guardrails: one-shot only, within 24 hours, at
/// most [`MAX_PROACTIVE_SCHEDULES`] active ones per companion.
async fn check_proactive_guardrails(
    context: &Arc<dyn HostContext>,
    new: &NewSchedule,
    run_at: &RunAt,
    id: &str,
    now: Timestamp,
) -> anyhow::Result<()> {
    let RunAt::OneShot(fire_at) = run_at else {
        return Err(ActionError::invalid(
            "run_at",
            "a self-schedule must be one-shot: a repeating one needs the person's own words, which make it theirs",
        )
        .into());
    };
    let ahead = fire_at.duration_since(now);
    if ahead <= SignedDuration::ZERO {
        return Err(
            ActionError::invalid("run_at", "a self-schedule must fire in the future").into(),
        );
    }
    if ahead > SignedDuration::from_secs(PROACTIVE_HORIZON_SECONDS) {
        return Err(ActionError::invalid(
            "run_at",
            "a self-schedule must fire within 24 hours; ask the person for anything further ahead",
        )
        .into());
    }
    if new
        .ttl_seconds
        .is_some_and(|ttl| ttl > MAX_PROACTIVE_TTL_SECONDS)
    {
        return Err(ActionError::invalid(
            "ttl_seconds",
            "a self-schedule stays deliverable for at most 24 hours",
        )
        .into());
    }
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

/// How long one firing stays deliverable: the schedule's own TTL, or the
/// default for a proactive self-schedule. A person's schedule that names no TTL
/// answers `None`, and its firing is delivered whenever the host comes back.
fn delivery_window(schedule: &StoredSchedule) -> Option<i64> {
    let seconds = schedule
        .entry
        .ttl_seconds
        .or_else(|| schedule.proactive.then_some(DEFAULT_PROACTIVE_TTL_SECONDS))?;
    Some(i64::try_from(seconds).unwrap_or(i64::MAX))
}

/// The longest a failed emit is retried: [`delivery_window`], or the default
/// when the schedule names no window at all, so no firing is retried forever.
fn retry_window(schedule: &StoredSchedule) -> i64 {
    delivery_window(schedule)
        .unwrap_or_else(|| i64::try_from(DEFAULT_PROACTIVE_TTL_SECONDS).unwrap_or(i64::MAX))
}

/// Whether the firing scheduled for `scheduled_at` is too old to deliver by
/// `now`, given the schedule's delivery window.
fn firing_expired(schedule: &StoredSchedule, scheduled_at: Timestamp, now: Timestamp) -> bool {
    let Some(window) = delivery_window(schedule) else {
        return false;
    };
    now.duration_since(scheduled_at) > SignedDuration::from_secs(window)
}

/// The delay before retrying a failed emit: [`RETRY_DELAY_SECONDS`], doubling
/// per attempt up to [`MAX_RETRY_DELAY_SECONDS`].
fn retry_delay(attempts: u32) -> SignedDuration {
    let doublings = i64::from(attempts.saturating_sub(1)).clamp(0, 16);
    let seconds = RETRY_DELAY_SECONDS.saturating_mul(1_i64 << doublings);
    SignedDuration::from_secs(seconds.min(MAX_RETRY_DELAY_SECONDS))
}

/// The instant a stimulus of this firing stops being worth delivering, when the
/// schedule names a window or is the companion's own.
fn expires_at(schedule: &StoredSchedule, scheduled_at: Timestamp) -> Option<String> {
    let window = delivery_window(schedule)?;
    scheduled_at
        .checked_add(SignedDuration::from_secs(window))
        .ok()
        .map(|instant| instant.to_string())
}

/// Retires a record: disabled, with no next firing.
fn disable(updated: &mut StoredSchedule) {
    updated.entry.enabled = false;
    updated.next_run_at = None;
}

/// Advances a repeating record to its next occurrence strictly after `now`,
/// which collapses every missed occurrence into the one being delivered. A
/// record whose `run_at` no longer computes is disabled rather than retried
/// every tick.
fn advance_repeating(
    updated: &mut StoredSchedule,
    schedule: &StoredSchedule,
    now: Timestamp,
    timezone: &TimeZone,
) {
    let next = parse_run_at(&schedule.entry.run_at, timezone)
        .and_then(|run_at| next_occurrence_after(&run_at, now, timezone));
    match next {
        Ok(Some(next)) => updated.next_run_at = Some(next.to_string()),
        Ok(None) => disable(updated),
        Err(error) => {
            warn!(
                id = %schedule.entry.id,
                %error,
                "disabling a schedule whose run_at no longer computes"
            );
            disable(updated);
        }
    }
}

/// The occurrence a due repeating schedule delivers: the latest one at or
/// before `now`, so several missed occurrences collapse into a single firing for
/// the most recent time. A one-shot delivers the instant it holds, and a
/// `run_at` that no longer computes delivers the firing it was stored with.
fn delivered_occurrence(
    schedule: &StoredSchedule,
    due_at: Timestamp,
    now: Timestamp,
    timezone: &TimeZone,
) -> Timestamp {
    if schedule.is_one_shot {
        return due_at;
    }
    let Ok(run_at) = parse_run_at(&schedule.entry.run_at, timezone) else {
        return due_at;
    };
    match latest_occurrence_at_or_before(&run_at, now, timezone) {
        Ok(Some(latest)) => latest,
        _ => due_at,
    }
}

/// The record a claim writes for `scheduled_at`: the firing is marked in
/// flight, a one-shot keeps nothing else so the record is deleted once it is
/// delivered, and a repeating one already moves on to its next occurrence.
fn claim(
    schedule: &StoredSchedule,
    scheduled_at: Timestamp,
    now: Timestamp,
    timezone: &TimeZone,
) -> StoredSchedule {
    let mut claimed = schedule.clone();
    claimed.inflight = Some(InflightFiring {
        scheduled_at: scheduled_at.to_string(),
        retry_at: None,
        attempts: 0,
    });
    claimed.next_run_at = None;
    if !schedule.is_one_shot {
        advance_repeating(&mut claimed, schedule, now, timezone);
    }
    claimed
}

/// Whether a claimed firing is ready for its emit: right after the claim, or
/// once its retry time has come.
fn inflight_due(inflight: &InflightFiring, now: Timestamp) -> bool {
    match inflight.retry_at.as_deref() {
        None => true,
        // An unreadable retry time is retried now rather than held back.
        Some(text) => Timestamp::from_str(text).map_or(true, |retry_at| retry_at <= now),
    }
}

/// Whether a record has anything for a pass at `now`: a claimed firing ready to
/// deliver, or a firing `now` has reached. A disabled record is left alone.
fn wants_processing(schedule: &StoredSchedule, now: Timestamp) -> bool {
    if !schedule.entry.enabled {
        return false;
    }
    if let Some(inflight) = &schedule.inflight {
        return inflight_due(inflight, now);
    }
    match schedule.next_run_at.as_deref() {
        Some(text) => Timestamp::from_str(text).map_or(true, |at| at <= now),
        None => false,
    }
}

/// Emits the `schedule.due` stimulus of one firing, with a deterministic id
/// (`sched:{id}:{scheduled_at}`) so a retried firing is never delivered twice.
async fn emit_due_stimulus(
    context: &Arc<dyn HostContext>,
    schedule: &StoredSchedule,
    scheduled_at: Timestamp,
) -> anyhow::Result<()> {
    let mut metadata = BTreeMap::from([
        (
            "label".to_owned(),
            json!(format!("予定：{}", schedule.entry.title)),
        ),
        ("schedule_id".to_owned(), json!(schedule.entry.id)),
    ]);
    if schedule.proactive {
        // The host reads this key name to tell the companion's own firing from
        // the person's; it is absent on every other schedule.
        metadata.insert("proactive".to_owned(), json!(true));
    }
    let stimulus = Stimulus {
        expires_at: expires_at(schedule, scheduled_at),
        id: format!("sched:{}:{}", schedule.entry.id, scheduled_at),
        kind: StimulusKind::ScheduleDue,
        urgency: Urgency::Queue,
        source_client_id: None,
        target_companion_id: schedule.entry.companion_id.clone(),
        text: Some(schedule.entry.text.clone()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata,
    };
    context.emit_stimulus(stimulus).await
}

/// Forgets a firing that will not be delivered: a one-shot schedule is deleted
/// and a repeating one keeps its next occurrence, without claiming a firing.
async fn discard(
    context: &Arc<dyn HostContext>,
    expected: &Value,
    schedule: &StoredSchedule,
) -> anyhow::Result<()> {
    if schedule.is_one_shot {
        replace(context, &schedule.entry.id, expected, None).await?;
        return Ok(());
    }
    let mut kept = schedule.clone();
    kept.inflight = None;
    replace(context, &schedule.entry.id, expected, Some(&kept)).await?;
    Ok(())
}

/// The state a delivered firing leaves: a one-shot schedule is deleted, a
/// repeating one keeps its next occurrence and records the firing.
async fn settle(
    context: &Arc<dyn HostContext>,
    expected: &Value,
    schedule: &StoredSchedule,
    now: Timestamp,
) -> anyhow::Result<()> {
    if schedule.is_one_shot {
        replace(context, &schedule.entry.id, expected, None).await?;
        return Ok(());
    }
    let mut delivered = schedule.clone();
    delivered.inflight = None;
    delivered.last_fired_at = Some(now.to_string());
    replace(context, &schedule.entry.id, expected, Some(&delivered)).await?;
    Ok(())
}

/// Puts a failed firing back for a later try, while the record still holds the
/// claim, and drops it once the retry window has passed.
async fn retry_later(
    context: &Arc<dyn HostContext>,
    expected: &Value,
    schedule: &StoredSchedule,
    inflight: &InflightFiring,
    scheduled_at: Timestamp,
    now: Timestamp,
) -> anyhow::Result<()> {
    let attempts = inflight.attempts.saturating_add(1);
    let retry_at = now.checked_add(retry_delay(attempts)).unwrap_or(now);
    let deadline = scheduled_at.checked_add(SignedDuration::from_secs(retry_window(schedule)));
    let passed = deadline.is_err() || deadline.is_ok_and(|deadline| retry_at > deadline);
    if passed {
        // The schedule's own words stay out of the log.
        warn!(
            id = %schedule.entry.id,
            attempts,
            "dropping a schedule firing that could not be delivered within its window"
        );
        return discard(context, expected, schedule).await;
    }
    let mut retrying = schedule.clone();
    retrying.inflight = Some(InflightFiring {
        scheduled_at: inflight.scheduled_at.clone(),
        retry_at: Some(retry_at.to_string()),
        attempts,
    });
    replace(context, &schedule.entry.id, expected, Some(&retrying)).await?;
    Ok(())
}

/// Delivers the claimed firing of `schedule`, whose stored value is `expected`:
/// emits it, or drops it, or puts it back for a later try. Answers whether a
/// stimulus was emitted.
async fn deliver(
    context: &Arc<dyn HostContext>,
    expected: &Value,
    schedule: &StoredSchedule,
    inflight: &InflightFiring,
    now: Timestamp,
) -> anyhow::Result<bool> {
    let id = schedule.entry.id.as_str();
    let deliverable = Timestamp::from_str(&inflight.scheduled_at)
        .ok()
        .filter(|scheduled_at| !firing_expired(schedule, *scheduled_at, now));
    let Some(scheduled_at) = deliverable else {
        warn!(
            id,
            scheduled_at = %inflight.scheduled_at,
            "dropping a schedule firing past its delivery window, or with an unreadable time"
        );
        discard(context, expected, schedule).await?;
        return Ok(false);
    };
    match emit_due_stimulus(context, schedule, scheduled_at).await {
        Ok(()) => {
            settle(context, expected, schedule, now).await?;
            Ok(true)
        }
        Err(error) => {
            warn!(
                id,
                %error,
                attempts = inflight.attempts.saturating_add(1),
                "a schedule firing could not be emitted"
            );
            retry_later(context, expected, schedule, inflight, scheduled_at, now).await?;
            Ok(false)
        }
    }
}

/// Processes one schedule against `now`: claims a due firing by writing the
/// state the claim decides, emits only once the claim applied, and re-reads
/// when it did not. Answers whether a stimulus was emitted.
async fn process_due(
    context: &Arc<dyn HostContext>,
    id: &str,
    now: Timestamp,
    timezone: &TimeZone,
) -> anyhow::Result<bool> {
    for _ in 0..CLAIM_ATTEMPTS {
        let Some((raw, schedule)) = load_with_raw(context, id).await? else {
            return Ok(false);
        };
        if !schedule.entry.enabled {
            return Ok(false);
        }
        if let Some(inflight) = schedule.inflight.clone() {
            if !inflight_due(&inflight, now) {
                return Ok(false);
            }
            return deliver(context, &raw, &schedule, &inflight, now).await;
        }
        let Some(next_run_at) = schedule.next_run_at.as_deref() else {
            return Ok(false);
        };
        let scheduled_at = match Timestamp::from_str(next_run_at) {
            Ok(scheduled_at) => scheduled_at,
            Err(error) => {
                warn!(id, %error, "disabling a schedule with an unreadable next_run_at");
                let mut retired = schedule.clone();
                disable(&mut retired);
                replace(context, id, &raw, Some(&retired)).await?;
                return Ok(false);
            }
        };
        if scheduled_at > now {
            return Ok(false);
        }
        let firing_at = delivered_occurrence(&schedule, scheduled_at, now, timezone);
        let claimed = claim(&schedule, firing_at, now, timezone);
        let Some(inflight) = claimed.inflight.clone() else {
            return Ok(false);
        };
        let claimed_value = serde_json::to_value(&claimed)?;
        if !replace(context, id, &raw, Some(&claimed)).await? {
            // The person or another pass wrote this record meanwhile: read it
            // again and decide from what it holds now.
            continue;
        }
        return deliver(context, &claimed_value, &claimed, &inflight, now).await;
    }
    warn!(
        id,
        "a schedule kept changing under its claim, so this pass leaves it"
    );
    Ok(false)
}

/// Fires every enabled schedule whose `next_run_at` has arrived by `now`:
/// claims it, emits its `schedule.due` stimulus and leaves the record in the
/// state the claim decided. Returns how many stimuli were emitted.
pub async fn check_due_at(context: &Arc<dyn HostContext>, now: Timestamp) -> anyhow::Result<usize> {
    let timezone = host_timezone(context).await?;
    let schedules = load_schedules(context).await?;
    let mut fired = 0;
    for schedule in schedules
        .iter()
        .filter(|schedule| wants_processing(schedule, now))
    {
        match process_due(context, &schedule.entry.id, now, &timezone).await {
            Ok(true) => fired += 1,
            Ok(false) => {}
            Err(error) => {
                warn!(id = %schedule.entry.id, %error, "a due schedule could not be processed");
            }
        }
    }
    Ok(fired)
}

/// How long until the earliest due or retry time among the stored schedules;
/// `None` when nothing is pending. The ticker sleeps this long, capped by its
/// own safety re-check.
pub async fn next_wake_in(
    context: &Arc<dyn HostContext>,
    now: Timestamp,
) -> anyhow::Result<Option<Duration>> {
    let mut earliest: Option<SignedDuration> = None;
    for schedule in load_schedules(context).await? {
        let remaining = if !schedule.entry.enabled {
            continue;
        } else if let Some(inflight) = &schedule.inflight {
            match inflight.retry_at.as_deref() {
                None => Some(SignedDuration::ZERO),
                Some(text) => Some(
                    Timestamp::from_str(text).map_or(SignedDuration::ZERO, |retry_at| {
                        retry_at.duration_since(now)
                    }),
                ),
            }
        } else {
            schedule.next_run_at.as_deref().map(|text| {
                Timestamp::from_str(text).map_or(SignedDuration::ZERO, |at| at.duration_since(now))
            })
        };
        let Some(remaining) = remaining else {
            continue;
        };
        earliest = Some(earliest.map_or(remaining, |held| held.min(remaining)));
    }
    Ok(earliest.map(|remaining| {
        if remaining <= SignedDuration::ZERO {
            Duration::ZERO
        } else {
            remaining.unsigned_abs()
        }
    }))
}

/// The arguments of the `schedule` tool.
///
/// There is no `proactive` flag: whether the schedule is the person's or the
/// companion's own follows from the turn that made the call. A `proactive` an
/// older model still sends is ignored.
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

/// Runs the head-pinned `schedule` tool for the calling companion: its
/// schedules only, bound to `call.companion_id`.
///
/// A call the person's own turn made is the person's schedule, so repeating,
/// far ahead and any number are allowed. Any other call is the companion's
/// self-schedule and is held to the guardrails of
/// [tasks](docs/features/tasks.md); `gate` is held across its count check and
/// its save, so two concurrent creates cannot both find room for a third.
///
/// A call without a companion is refused rather than served host-wide: this
/// tool manages one companion's own schedules and nothing else.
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
    let args: ScheduleToolArgs = match serde_json::from_value(call.arguments.clone()) {
        Ok(args) => args,
        Err(error) => {
            return Ok(tool_error(format!("invalid schedule arguments: {error}")));
        }
    };
    match args.action.as_str() {
        "list" => tool_list(context, &companion).await,
        "create" => tool_create(context, &companion, args, call.asked_by_person, gate).await,
        "delete" => tool_delete(context, &companion, args, call.asked_by_person).await,
        other => Ok(tool_error(format!(
            "unknown schedule action `{other}`; expected list, create or delete"
        ))),
    }
}

/// The tool's `list`: the calling companion's schedules, sorted.
async fn tool_list(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> anyhow::Result<ToolCallOutput> {
    let entries: Vec<ScheduleEntry> = list_schedules(context)
        .await?
        .iter()
        .filter(|schedule| schedule.entry.companion_id.as_ref() == Some(companion))
        .map(|schedule| schedule.entry.clone())
        .collect();
    tool_ok(&ScheduleListResponse { entries })
}

/// The tool's `create`: binds the schedule to the calling companion and refuses
/// to overwrite a schedule that belongs to somebody else, or, from the
/// companion's own turn, one the person set.
///
/// The person's own words make it theirs, so nothing is guarded. The
/// companion's own is a self-schedule: the proactive guardrails apply, and the
/// create gate keeps the count honest while two saves run at once.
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
    {
        if existing.entry.companion_id.as_ref() != Some(companion) {
            return Ok(tool_error(format!(
                "the schedule `{id}` belongs to someone else, so this companion never overwrites it"
            )));
        }
        if !asked_by_person && !existing.proactive {
            return Ok(tool_error(format!(
                "the schedule `{id}` is the person's own, so only they or their own turn changes it"
            )));
        }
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
    if asked_by_person {
        return save_tool_schedule(context, new).await;
    }
    let _held = gate.lock().await;
    if let Err(error) = check_tool_schedule(context, &new, Timestamp::now()).await {
        return match error.downcast_ref::<ActionError>() {
            Some(action_error) => Ok(tool_error(action_error.to_string())),
            None => Err(error),
        };
    }
    save_tool_schedule(context, new).await
}

/// Stores one tool schedule, answering a validation failure as a tool error the
/// model can act on.
async fn save_tool_schedule(
    context: &Arc<dyn HostContext>,
    new: NewSchedule,
) -> anyhow::Result<ToolCallOutput> {
    match save_schedule(context, new, Timestamp::now()).await {
        Ok(schedule) => tool_ok(&schedule.entry),
        Err(error) => match error.downcast_ref::<ActionError>() {
            Some(action_error) => Ok(tool_error(action_error.to_string())),
            None => Err(error),
        },
    }
}

/// The tool's `delete`: one of the calling companion's schedules, and a missing
/// one is reported rather than silently ignored.
///
/// A turn the person's own words started may cancel any of that companion's
/// schedules. The companion's own turn only cancels the ones it made itself, so
/// it never quietly removes a schedule the person set.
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
    if schedule.entry.companion_id.as_ref() != Some(companion) {
        return Ok(tool_error(format!(
            "the schedule `{id}` belongs to another companion, so this companion never cancels it"
        )));
    }
    if !asked_by_person && !schedule.proactive {
        return Ok(tool_error(format!(
            "the schedule `{id}` is the person's own, so only they or their own turn cancels it"
        )));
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
        schedule_actions::LIST => action_list(context, params).await,
        schedule_actions::SAVE => action_save(context, params).await,
        schedule_actions::DELETE => action_delete(context, params).await,
        other => Err(ActionError::not_found(format!("unknown action `{other}`")).into()),
    }
}

/// `schedule.list`: every schedule, or only one companion's when filtered,
/// sorted by `created_at` then `id`.
async fn action_list(context: &Arc<dyn HostContext>, params: Value) -> anyhow::Result<Value> {
    let filter: ScheduleListParams = if params.is_null() {
        ScheduleListParams::default()
    } else {
        serde_json::from_value(params).map_err(|error| {
            ActionError::invalid_input(format!("invalid schedule.list params: {error}"))
        })?
    };
    let entries: Vec<ScheduleEntry> = list_schedules(context)
        .await?
        .iter()
        .filter(|schedule| {
            filter.companion_id.is_none() || schedule.entry.companion_id == filter.companion_id
        })
        .map(|schedule| schedule.entry.clone())
        .collect();
    Ok(serde_json::to_value(ScheduleListResponse { entries })?)
}

/// `schedule.save`: validates and stores one schedule, preserving the
/// created_at and the proactive flag of the record it overwrites. The companion
/// the request names binds the schedule there; a request that names none keeps
/// the binding the record already holds.
async fn action_save(context: &Arc<dyn HostContext>, params: Value) -> anyhow::Result<Value> {
    let request: ScheduleSaveRequest = serde_json::from_value(params).map_err(|error| {
        ActionError::invalid_input(format!("invalid schedule.save params: {error}"))
    })?;
    let existing = match request.id.as_deref() {
        Some(id) => load_schedule(context, id).await?,
        None => None,
    };
    let companion_id = request.companion_id.clone().or_else(|| {
        existing
            .as_ref()
            .and_then(|old| old.entry.companion_id.clone())
    });
    let new = NewSchedule {
        id: request.id,
        title: request.title,
        run_at: request.run_at,
        text: request.text,
        ttl_seconds: request.ttl_seconds,
        enabled: request.enabled,
        companion_id,
        proactive: existing.as_ref().is_some_and(|old| old.proactive),
    };
    let saved = save_schedule(context, new, Timestamp::now()).await?;
    Ok(serde_json::to_value(&saved.entry)?)
}

/// `schedule.delete`: removes one schedule, idempotently.
async fn action_delete(context: &Arc<dyn HostContext>, params: Value) -> anyhow::Result<Value> {
    let request: ScheduleDeleteRequest = serde_json::from_value(params).map_err(|error| {
        ActionError::invalid_input(format!("invalid schedule.delete params: {error}"))
    })?;
    delete_schedule(context, &request.id).await?;
    Ok(Value::Null)
}
