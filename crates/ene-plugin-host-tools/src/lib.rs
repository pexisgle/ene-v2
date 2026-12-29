#![forbid(unsafe_code)]

//! The built-in Host tools plugin (`ene.host-tools`): IANA-timezone one-shot
//! and repeating schedules (`schedule.v1`), the head-pinned `schedule` tool
//! the dialogue head uses to manage the calling companion's schedules, and
//! the background ticker that turns a due schedule into a `schedule.due`
//! stimulus.
//!
//! The crate depends only on `ene-plugin-abi`, `ene-domain` and general
//! ecosystem crates — never on the kernel, the store or another plugin, so
//! the person can turn it off or replace it without touching anything else
//! ([plugins](docs/design/plugins.md) 5-1).

pub mod schedule;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use ene_domain::id::PluginId;
use ene_domain::settings::{SettingField, SettingType};
use ene_domain::types::{LocalizedText, Risk, ToolDef, ToolExposure};
use ene_plugin_abi::actions::{SCHEDULE_V1, schedule_actions};
use ene_plugin_abi::descriptor::PluginDescriptor;
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::{BoxFuture, Extension, HostContext, HostPlugin, PluginToolCall};
use jiff::Timestamp;
use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The plugin id every declaration and storage namespace uses.
pub const PLUGIN_ID: &str = "ene.host-tools";

/// The name of the head-pinned schedule tool.
pub const SCHEDULE_TOOL: &str = "schedule";

/// The default ticker interval: how often due schedules are checked.
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(15);

/// The ticker task running while the plugin is initialized.
#[derive(Debug)]
struct TickerTask {
    cancel: CancellationToken,
    join: JoinHandle<()>,
}

/// The host context the plugin was initialized with, while it still is.
#[derive(Default)]
struct ContextSlot(RwLock<Option<Arc<dyn HostContext>>>);

impl std::fmt::Debug for ContextSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("ContextSlot")
            .field(&self.0.read().is_some())
            .finish()
    }
}

/// The tick interval, defaulting to [`DEFAULT_TICK_INTERVAL`].
#[derive(Debug)]
struct TickInterval(Duration);

impl Default for TickInterval {
    fn default() -> Self {
        Self(DEFAULT_TICK_INTERVAL)
    }
}

/// The built-in host tools plugin: schedules and their ticker.
#[derive(Debug, Default)]
pub struct HostToolsPlugin {
    tick_interval: TickInterval,
    context: ContextSlot,
    ticker: Mutex<Option<TickerTask>>,
}

impl HostToolsPlugin {
    /// A plugin with the default 15-second tick.
    pub fn new() -> Self {
        Self::default()
    }

    /// A plugin whose ticker fires every `interval`: fast, deterministic
    /// tests.
    pub fn with_tick_interval(interval: Duration) -> Self {
        Self {
            tick_interval: TickInterval(interval),
            ..Self::default()
        }
    }

    /// The host context, when the plugin is initialized.
    fn context(&self) -> anyhow::Result<Arc<dyn HostContext>> {
        self.context
            .0
            .read()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("{PLUGIN_ID} is not initialized"))
    }

    /// Fires every schedule due by `now`: the deterministic-clock entry the
    /// ticker and the tests share.
    pub async fn check_due_at(&self, now: Timestamp) -> anyhow::Result<usize> {
        let context = self.context()?;
        schedule::check_due_at(&context, now).await
    }

    /// Stores the context and spawns the ticker, cancelling any previous one.
    async fn start_ticker(
        &self,
        context: Arc<dyn HostContext>,
        settings: &Map<String, Value>,
    ) -> anyhow::Result<()> {
        self.stop_ticker().await;
        *self.context.0.write() = Some(context.clone());
        let interval = settings_interval(settings).unwrap_or(self.tick_interval.0);
        let interval = if interval.is_zero() {
            DEFAULT_TICK_INTERVAL
        } else {
            interval
        };
        let cancel = CancellationToken::new();
        let join = spawn_ticker(context, interval, cancel.clone());
        *self.ticker.lock() = Some(TickerTask { cancel, join });
        Ok(())
    }

    /// Cancels the ticker and awaits its exit, so no orphan task remains.
    async fn stop_ticker(&self) {
        let Some(task) = self.ticker.lock().take() else {
            return;
        };
        task.cancel.cancel();
        if let Err(error) = task.join.await
            && !error.is_cancelled()
        {
            tracing::warn!(%error, "the schedule ticker did not exit cleanly");
        }
        *self.context.0.write() = None;
    }
}

/// The `poll_interval_seconds` setting as a duration, when it is a positive
/// number of seconds.
fn settings_interval(settings: &Map<String, Value>) -> Option<Duration> {
    let seconds = settings.get("poll_interval_seconds")?.as_f64()?;
    if seconds <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds).ok()
}

/// Spawns the cancellable ticker that fires due schedules every `interval`.
/// The first tick waits one interval, so initializing never fires a schedule
/// behind the caller's back.
fn spawn_ticker(
    context: Arc<dyn HostContext>,
    interval: Duration,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + interval;
        let mut ticker = tokio::time::interval_at(start, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    if let Err(error) = schedule::check_due_at(&context, Timestamp::now()).await {
                        tracing::warn!(%error, "the schedule tick failed");
                    }
                }
            }
        }
    })
}

/// The descriptor the host registers: the `schedule.v1` action set, the
/// head-pinned `schedule` tool and the poll interval setting.
fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        LocalizedText::ByLocale(BTreeMap::from([
            ("en".to_owned(), "Host tools".to_owned()),
            ("ja".to_owned(), "ホストツール".to_owned()),
        ])),
        env!("CARGO_PKG_VERSION"),
        LocalizedText::ByLocale(BTreeMap::from([
            ("en".to_owned(), "Schedules and host-side tools".to_owned()),
            ("ja".to_owned(), "予定とホスト側ツール".to_owned()),
        ])),
    );
    descriptor.stores_conversation_data = false;
    descriptor.stimulus_sources = true;
    descriptor.action_sets.insert(
        SCHEDULE_V1.to_owned(),
        vec![
            schedule_actions::LIST.to_owned(),
            schedule_actions::SAVE.to_owned(),
            schedule_actions::DELETE.to_owned(),
        ],
    );
    descriptor.tools.push(schedule_tool());
    descriptor.settings.push(poll_interval_setting());
    descriptor
}

/// The head-pinned `schedule` tool: the dialogue head keeps it pinned to
/// manage the calling companion's schedules without blocking the turn.
fn schedule_tool() -> ToolDef {
    ToolDef {
        name: SCHEDULE_TOOL.to_owned(),
        title: LocalizedText::ByLocale(BTreeMap::from([
            ("en".to_owned(), "Schedule".to_owned()),
            ("ja".to_owned(), "予定".to_owned()),
        ])),
        description: "List, create or delete the calling companion's schedules. \
            `run_at` is an ISO 8601 datetime (one-shot) or a 5-field cron expression \
            (repeating), interpreted in the host's timezone. A `proactive` schedule is \
            one the companion sets for itself: one-shot, within 24 hours, at most 3 \
            active at once."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "create", "delete"],
                    "description": "What to do."
                },
                "id": {
                    "type": "string",
                    "description": "The schedule id; create overwrites it, delete removes it."
                },
                "title": { "type": "string" },
                "run_at": {
                    "type": "string",
                    "description": "An ISO 8601 datetime or a 5-field cron expression."
                },
                "text": {
                    "type": "string",
                    "description": "The stimulus text delivered when the schedule fires."
                },
                "ttl_seconds": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "How long a missed firing stays deliverable."
                },
                "proactive": {
                    "type": "boolean",
                    "description": "Whether the companion schedules this for itself."
                }
            },
            "required": ["action"]
        }),
        exposure: ToolExposure::HeadPinned,
        risk: Risk::Mutating,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: Some(3_000),
        subjects: Vec::new(),
        immediate: true,
    }
}

/// The `poll_interval_seconds` setting: how often the ticker checks for due
/// schedules.
fn poll_interval_setting() -> SettingField {
    SettingField {
        key: "poll_interval_seconds".to_owned(),
        label: LocalizedText::ByLocale(BTreeMap::from([
            (
                "en".to_owned(),
                "Schedule poll interval (seconds)".to_owned(),
            ),
            ("ja".to_owned(), "予定の確認間隔（秒）".to_owned()),
        ])),
        description: None,
        kind: SettingType::Number,
        required: false,
        choices: Vec::new(),
        default_value: Some(json!(15)),
        fields: Vec::new(),
        item_fields: Vec::new(),
    }
}

impl HostPlugin for HostToolsPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }

    fn initialize(
        &self,
        context: Arc<dyn HostContext>,
        settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.start_ticker(context, &settings).await })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.stop_ticker().await;
            Ok(())
        })
    }
}

impl Extension for HostToolsPlugin {
    fn call_tool(&self, call: PluginToolCall) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
        Box::pin(async move {
            let context = self.context()?;
            schedule::handle_tool_call(&context, &call).await
        })
    }

    fn invoke_action(&self, action: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let context = self.context();
        let action = action.to_owned();
        Box::pin(async move {
            let context = context?;
            schedule::invoke_action(&context, &action, params).await
        })
    }
}
