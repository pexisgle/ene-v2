//! Schedules (`schedule.v1`): storage in the plugin's namespaced KV, `run_at`
//! parsing (a one-shot instant or a repeating 5-field cron in the host's IANA
//! timezone), the proactive self-schedule guardrails, and the due-firing pass
//! that turns a due schedule into a `schedule.due` stimulus.
//!
//! Everything is stored under `schedule/{id}` with `DataClass::Settings`, so a
//! history erase keeps the person's schedules ([plugins](docs/design/plugins.md)
//! 4). Every schedule the companion sets for itself through the `schedule`
//! tool is `proactive` and is held to the guardrails of
//! [tasks](docs/features/tasks.md): one-shot, within 24 hours, at most three
//! active per companion. Only the person's own settings route may create a
//! repeating, longer or larger schedule.

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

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

/// One schedule as stored: the public [`ScheduleEntry`] plus the fields the
/// ticker needs — the companion binding, the kind, and the firing cursors.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredSchedule {
    #[serde(flatten)]
    pub entry: ScheduleEntry,
    /// The companion the schedule fires for; absent for a host-wide one.
    #[serde(default)]
    pub companion_id: Option<CompanionId>,
    /// Whether `run_at` is a one-shot instant rather than a repeating cron.
    #[serde(default)]
    pub is_one_shot: bool,
    /// Whether the companion scheduled it for itself (guardrailed).
    #[serde(default)]
    pub proactive: bool,
    /// The next firing, as an RFC 3339 UTC instant.
    #[serde(default)]
    pub next_run_at: Option<String>,
    /// The last firing, as an RFC 3339 UTC instant.
    #[serde(default)]
    pub last_fired_at: Option<String>,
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
                    format!("the cron expression has no upcoming occurrence: {error}"),
                )
            })?;
            Ok(Some(next.timestamp()))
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
            companion_id: None,
            id,
            title: title.to_owned(),
            run_at: new.run_at.trim().to_owned(),
            text: new.text,
            ttl_seconds: new.ttl_seconds,
            enabled: new.enabled,
            created_at,
        },
        companion_id: new.companion_id,
        is_one_shot: run_at.is_one_shot(),
        proactive: new.proactive,
        next_run_at,
        last_fired_at: existing.and_then(|old| old.last_fired_at),
    };
    store_schedule(context, &schedule).await?;
    Ok(schedule)
}

/// The first `next_run_at` of a freshly saved schedule: a one-shot keeps its
/// own instant (a past one stays deliverable within its TTL), a cron takes its
/// next occurrence after `now`.
fn initial_next_run_at(
    run_at: &RunAt,
    now: Timestamp,
    timezone: &TimeZone,
) -> anyhow::Result<Option<String>> {
    match run_at {
        RunAt::OneShot(instant) => Ok(Some(instant.to_string())),
        RunAt::Cron(_) => {
            Ok(next_occurrence_after(run_at, now, timezone)?.map(|next| next.to_string()))
        }
    }
}

/// The proactive self-schedule guardrails of [tasks](docs/features/tasks.md),
/// enforced on every schedule the `schedule` tool creates: one-shot only,
/// firing within 24 hours, at most [`MAX_PROACTIVE_SCHEDULES`] active per
/// companion.
async fn check_tool_schedule(
    context: &Arc<dyn HostContext>,
    new: &NewSchedule,
) -> anyhow::Result<()> {
    let timezone = host_timezone(context).await?;
    let run_at = parse_run_at(&new.run_at, &timezone)?;
    let id = new
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("");
    check_proactive_guardrails(context, new, &run_at, id, Timestamp::now()).await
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
            "a proactive schedule must be one-shot, not a repeating cron",
        )
        .into());
    };
    let ahead = fire_at.duration_since(now);
    if ahead <= SignedDuration::ZERO {
        return Err(
            ActionError::invalid("run_at", "a proactive schedule must fire in the future").into(),
        );
    }
    if ahead > SignedDuration::from_secs(PROACTIVE_HORIZON_SECONDS) {
        return Err(ActionError::invalid(
            "run_at",
            "a proactive schedule must fire within 24 hours",
        )
        .into());
    }
    if new
        .ttl_seconds
        .is_some_and(|ttl| ttl > MAX_PROACTIVE_TTL_SECONDS)
    {
        return Err(ActionError::invalid(
            "ttl_seconds",
            "a proactive schedule stays deliverable for at most 24 hours",
        )
        .into());
    }
    let active = load_schedules(context)
        .await?
        .iter()
        .filter(|old| {
            old.proactive
                && old.entry.enabled
                && old.companion_id == new.companion_id
                && old.entry.id != id
        })
        .count();
    if active >= MAX_PROACTIVE_SCHEDULES {
        return Err(ActionError::invalid_input(format!(
            "at most {MAX_PROACTIVE_SCHEDULES} active proactive schedules per companion"
        ))
        .into());
    }
    Ok(())
}

/// Whether the firing scheduled for `scheduled_at` is too old to deliver by
/// `now`, given the schedule's TTL.
fn firing_expired(schedule: &StoredSchedule, scheduled_at: Timestamp, now: Timestamp) -> bool {
    let Some(ttl_seconds) = schedule.entry.ttl_seconds else {
        return false;
    };
    let ttl = i64::try_from(ttl_seconds).unwrap_or(i64::MAX);
    now.duration_since(scheduled_at) > SignedDuration::from_secs(ttl)
}

/// Retires a record: disabled, with no next firing.
fn disable(updated: &mut StoredSchedule) {
    updated.entry.enabled = false;
    updated.next_run_at = None;
}

/// Advances a repeating record to its next occurrence strictly after `now`. A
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

/// Emits the `schedule.due` stimulus of one firing, with a deterministic id
/// (`sched:{id}:{scheduled_at}`) so a retried firing is never delivered twice.
async fn emit_due_stimulus(
    context: &Arc<dyn HostContext>,
    schedule: &StoredSchedule,
    scheduled_at: Timestamp,
) -> anyhow::Result<()> {
    let stimulus = Stimulus {
        expires_at: None,
        id: format!("sched:{}:{}", schedule.entry.id, scheduled_at),
        kind: StimulusKind::ScheduleDue,
        urgency: Urgency::Queue,
        source_client_id: None,
        target_companion_id: schedule.companion_id.clone(),
        text: Some(schedule.entry.text.clone()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: BTreeMap::from([
            (
                "label".to_owned(),
                json!(format!("予定：{}", schedule.entry.title)),
            ),
            ("schedule_id".to_owned(), json!(schedule.entry.id)),
        ]),
    };
    context.emit_stimulus(stimulus).await
}

/// Processes one schedule against `now`. Answers whether a stimulus was
/// emitted; a record that is not due yet, or whose firing expired, answers
/// `false`.
async fn process_due(
    context: &Arc<dyn HostContext>,
    schedule: &StoredSchedule,
    now: Timestamp,
    timezone: &TimeZone,
) -> anyhow::Result<bool> {
    let Some(next_run_at) = schedule.next_run_at.as_deref() else {
        return Ok(false);
    };
    let scheduled_at = match Timestamp::from_str(next_run_at) {
        Ok(scheduled_at) => scheduled_at,
        Err(error) => {
            warn!(
                id = %schedule.entry.id,
                %error,
                "disabling a schedule with an unreadable next_run_at"
            );
            let mut updated = schedule.clone();
            disable(&mut updated);
            store_schedule(context, &updated).await?;
            return Ok(false);
        }
    };
    if scheduled_at > now {
        return Ok(false);
    }
    let expired = firing_expired(schedule, scheduled_at, now);
    let mut updated = schedule.clone();
    if expired {
        warn!(id = %schedule.entry.id, "skipping an expired schedule firing");
    } else {
        emit_due_stimulus(context, schedule, scheduled_at).await?;
        updated.last_fired_at = Some(now.to_string());
    }
    if schedule.is_one_shot {
        disable(&mut updated);
    } else {
        advance_repeating(&mut updated, schedule, now, timezone);
    }
    store_schedule(context, &updated).await?;
    Ok(!expired)
}

/// Fires every enabled schedule whose `next_run_at` has arrived by `now`:
/// emits its `schedule.due` stimulus and retires or advances the record.
/// Returns how many stimuli were emitted.
pub async fn check_due_at(context: &Arc<dyn HostContext>, now: Timestamp) -> anyhow::Result<usize> {
    let timezone = host_timezone(context).await?;
    let schedules = load_schedules(context).await?;
    let mut fired = 0;
    for schedule in schedules.iter().filter(|schedule| schedule.entry.enabled) {
        match process_due(context, schedule, now, &timezone).await {
            Ok(true) => fired += 1,
            Ok(false) => {}
            Err(error) => {
                warn!(id = %schedule.entry.id, %error, "a due schedule could not be processed");
            }
        }
    }
    Ok(fired)
}

/// The arguments of the `schedule` tool.
///
/// There is no `proactive` flag: every schedule this tool creates is the
/// companion's own self-schedule, so every one of them is guardrailed. A
/// `proactive` an older model still sends is ignored.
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
/// A call without a companion is refused rather than served host-wide: this
/// tool manages one companion's own schedules and nothing else.
pub async fn handle_tool_call(
    context: &Arc<dyn HostContext>,
    call: &PluginToolCall,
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
        "create" => tool_create(context, &companion, args).await,
        "delete" => tool_delete(context, &companion, args).await,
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
        .filter(|schedule| schedule.companion_id.as_ref() == Some(companion))
        .map(|schedule| schedule.entry.clone())
        .collect();
    tool_ok(&ScheduleListResponse { entries })
}

/// The tool's `create`: binds the schedule to the calling companion as its
/// own self-schedule, so the proactive guardrails always apply, and refuses to
/// overwrite a schedule that belongs to somebody else.
async fn tool_create(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: ScheduleToolArgs,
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
        && existing.companion_id.as_ref() != Some(companion)
    {
        return Ok(tool_error(format!(
            "the schedule `{id}` belongs to someone else, so this companion never overwrites it"
        )));
    }
    let new = NewSchedule {
        id: args.id,
        title,
        run_at,
        text,
        ttl_seconds: args.ttl_seconds,
        enabled: true,
        companion_id: Some(companion.clone()),
        // Every schedule this tool creates is the companion's own, so the
        // guardrails below apply to all of them.
        proactive: true,
    };
    if let Err(error) = check_tool_schedule(context, &new).await {
        return match error.downcast_ref::<ActionError>() {
            Some(action_error) => Ok(tool_error(action_error.to_string())),
            None => Err(error),
        };
    }
    match save_schedule(context, new, Timestamp::now()).await {
        Ok(schedule) => tool_ok(&schedule.entry),
        Err(error) => match error.downcast_ref::<ActionError>() {
            Some(action_error) => Ok(tool_error(action_error.to_string())),
            None => Err(error),
        },
    }
}

/// The tool's `delete`: only the calling companion's own schedule, and a
/// missing one is reported rather than silently ignored.
async fn tool_delete(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: ScheduleToolArgs,
) -> anyhow::Result<ToolCallOutput> {
    let Some(id) = args.id else {
        return Ok(tool_error("schedule delete needs `id`"));
    };
    match load_schedule(context, &id).await? {
        Some(schedule) if schedule.companion_id.as_ref() == Some(companion) => {
            delete_schedule(context, &id).await?;
            tool_ok(&json!({ "deleted": id }))
        }
        _ => Ok(tool_error(format!("no schedule `{id}` for this companion"))),
    }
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
            filter.companion_id.is_none() || schedule.companion_id == filter.companion_id
        })
        .map(|schedule| schedule.entry.clone())
        .collect();
    Ok(serde_json::to_value(ScheduleListResponse { entries })?)
}

/// `schedule.save`: validates and stores one schedule, preserving the
/// created_at, companion binding and proactive flag of the record it
/// overwrites.
async fn action_save(context: &Arc<dyn HostContext>, params: Value) -> anyhow::Result<Value> {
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
        companion_id: existing.as_ref().and_then(|old| old.companion_id.clone()),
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
