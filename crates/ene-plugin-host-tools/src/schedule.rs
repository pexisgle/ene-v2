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
enum RunAt {
    OneShot(Timestamp),
    Cron(Box<Cron>),
}

/// Parses `run_at` as an RFC 3339 instant, a local `YYYY-MM-DDTHH:MM(:SS)`
/// datetime read in `timezone`, or a repeating 5-field cron expression.
fn parse_run_at(run_at: &str, timezone: &TimeZone) -> Result<RunAt, ActionError> {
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
fn next_occurrence(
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
async fn host_timezone(context: &Arc<dyn HostContext>) -> anyhow::Result<TimeZone> {
    let name = context.host_timezone().await?;
    TimeZone::get(&name)
        .map_err(|error| anyhow!("the host timezone {name} is not a known IANA zone: {error}"))
}

/// The storage key of one schedule.
fn storage_key(id: &str) -> String {
    format!("{STORAGE_PREFIX}{id}")
}

/// One stored record together with the exact value the host holds, so a move can
/// be written only when the person has not changed it meanwhile.
async fn load(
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
async fn load_schedule(
    context: &Arc<dyn HostContext>,
    id: &str,
) -> anyhow::Result<Option<StoredSchedule>> {
    let key = storage_key(id);
    Ok(load(context, &key).await?.map(|(_, schedule)| schedule))
}

/// Every stored schedule, skipping a record that no longer decodes.
async fn load_schedules(context: &Arc<dyn HostContext>) -> anyhow::Result<Vec<StoredSchedule>> {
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
async fn entries(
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
async fn replace(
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
