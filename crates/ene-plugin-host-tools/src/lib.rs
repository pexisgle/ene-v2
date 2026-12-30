#![forbid(unsafe_code)]

//! The built-in Host tools plugin (`ene.host-tools`): IANA-timezone one-shot
//! and repeating schedules (`schedule.v1`), the head-pinned `schedule` tool
//! the dialogue head uses to manage the calling companion's schedules, and
//! the background ticker that turns a due schedule into a `schedule.due`
//! stimulus.
//!
//! The ticker sleeps until the earliest due or retry time and is woken by every
//! save and delete, with a safety re-check of at most [`SAFETY_RECHECK`] so a
//! clock change or a machine that was suspended is noticed.
//!
//! The crate depends only on `ene-plugin-abi`, `ene-domain` and general
//! ecosystem crates — never on the kernel, the store or another plugin, so
//! the person can turn it off or replace it without touching anything else
//! ([plugins](docs/design/plugins.md) 5-1).

pub mod schedule;

use std::sync::Arc;
use std::time::Duration;

use ene_domain::id::PluginId;
use ene_domain::types::{LocalizedText, Risk, ToolDef, ToolExposure};
use ene_plugin_abi::actions::{SCHEDULE_V1, schedule_actions};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, PluginDescriptor};
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, ToolCallOutput};
use ene_plugin_abi::host::{
    BoxFuture, Extension, HostContext, HostPlugin, HostSlot, PluginToolCall,
};
use jiff::Timestamp;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// The plugin id every declaration and storage namespace uses.
pub const PLUGIN_ID: &str = "ene.host-tools";

/// The name of the head-pinned schedule tool.
pub const SCHEDULE_TOOL: &str = "schedule";

/// The longest the ticker sleeps without looking again, so a clock change or a
/// suspended machine is noticed instead of a due schedule waiting for hours.
pub const SAFETY_RECHECK: Duration = Duration::from_secs(10 * 60);

/// The shortest the ticker sleeps, so a record it could not finish does not
/// spin the loop.
const MIN_TICK: Duration = Duration::from_millis(250);

/// The ticker task running while the plugin is initialized.
#[derive(Debug)]
struct TickerTask {
    cancel: CancellationToken,
    join: JoinHandle<()>,
}

/// The clock the ticker reads: the system time in the host, a test's own in a
/// deterministic test.
#[derive(Clone)]
struct Clock(Arc<dyn Fn() -> Timestamp + Send + Sync>);

impl Clock {
    /// The current instant.
    fn now(&self) -> Timestamp {
        (self.0)()
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self(Arc::new(Timestamp::now))
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Clock")
    }
}

/// The built-in host tools plugin: schedules and their ticker.
///
/// The ticker lives behind an async mutex so `initialize` and `shutdown`
/// serialize: two concurrent initializes can never leave two tickers firing
/// the same schedules. The create gate serializes the `schedule` tool's count
/// check and save, so two concurrent self-schedules cannot exceed the limit.
#[derive(Debug)]
pub struct HostToolsPlugin {
    context: HostSlot,
    ticker: Mutex<Option<TickerTask>>,
    /// Wakes the ticker after a save or delete, so a new firing is picked up
    /// without waiting for the safety re-check.
    wake: Arc<Notify>,
    /// Serializes the self-schedule count check with the save it guards.
    create_gate: Mutex<()>,
    clock: Clock,
    /// Whether `initialize` starts the ticker.
    ticker_enabled: bool,
}

impl Default for HostToolsPlugin {
    fn default() -> Self {
        Self {
            context: HostSlot::new(),
            ticker: Mutex::new(None),
            wake: Arc::new(Notify::new()),
            create_gate: Mutex::new(()),
            clock: Clock::default(),
            ticker_enabled: true,
        }
    }
}

impl HostToolsPlugin {
    /// The plugin the host registers: one ticker reading the system clock.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same plugin without its ticker, for a test that reads the store
    /// itself and for an embedder that drives the due pass with
    /// [`Self::check_due_at`].
    pub fn detached() -> Self {
        Self {
            ticker_enabled: false,
            ..Self::default()
        }
    }

    /// The same plugin reading `clock` instead of the system time, so a test
    /// can move time forward without waiting for it.
    pub fn with_clock(clock: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        Self {
            clock: Clock(Arc::new(clock)),
            ..Self::default()
        }
    }

    /// Fires every schedule due by `now`: the deterministic-clock entry the
    /// ticker and the tests share.
    pub async fn check_due_at(&self, now: Timestamp) -> anyhow::Result<usize> {
        let context = self.context.get()?;
        schedule::check_due_at(&context, now).await
    }

    /// Stores the context and spawns the ticker, cancelling any previous one
    /// first. The whole replacement is serialized, so a second caller waits
    /// and then replaces the ticker instead of leaving two running.
    ///
    /// The ticker's first pass is a full due check, which also resumes a firing
    /// a crash left in flight.
    async fn start_ticker(&self, context: Arc<dyn HostContext>) -> anyhow::Result<()> {
        let mut ticker = self.ticker.lock().await;
        stop_locked(&mut ticker, &self.context).await;
        self.context.set(context.clone());
        if !self.ticker_enabled {
            return Ok(());
        }
        let cancel = CancellationToken::new();
        let join = spawn_ticker(
            context,
            self.wake.clone(),
            self.clock.clone(),
            cancel.clone(),
        );
        *ticker = Some(TickerTask { cancel, join });
        Ok(())
    }

    /// Cancels the ticker and awaits its exit, so no orphan task remains.
    async fn stop_ticker(&self) {
        let mut ticker = self.ticker.lock().await;
        stop_locked(&mut ticker, &self.context).await;
    }
}

/// Cancels the ticker held, waits for it to exit and lets go of the context it
/// ran with.
async fn stop_locked(ticker: &mut Option<TickerTask>, context: &HostSlot) {
    if let Some(task) = ticker.take() {
        task.cancel.cancel();
        if let Err(error) = task.join.await
            && !error.is_cancelled()
        {
            tracing::warn!(%error, "the schedule ticker did not exit cleanly");
        }
    }
    context.clear();
}

/// Spawns the cancellable ticker: it fires what is due, then sleeps until the
/// earliest due or retry time — never longer than [`SAFETY_RECHECK`] and never
/// less than [`MIN_TICK`] — and wakes at once when a save or delete says the
/// records moved.
fn spawn_ticker(
    context: Arc<dyn HostContext>,
    wake: Arc<Notify>,
    clock: Clock,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match schedule::check_due_at(&context, clock.now()).await {
                Ok(_) => {}
                Err(error) => tracing::warn!(%error, "the schedule tick failed"),
            }
            let sleep = match schedule::next_wake_in(&context, clock.now()).await {
                Ok(Some(remaining)) => remaining.clamp(MIN_TICK, SAFETY_RECHECK),
                Ok(None) => SAFETY_RECHECK,
                Err(error) => {
                    tracing::warn!(%error, "the schedule tick could not read its next waking");
                    SAFETY_RECHECK
                }
            };
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(sleep) => {}
                () = wake.notified() => {}
            }
        }
    })
}

/// The descriptor the host registers: the `schedule.v1` action set, the
/// head-pinned `schedule` tool and the one hook a deleted companion needs.
fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        LocalizedText::ja_en("ホストツール", "Host tools"),
        env!("CARGO_PKG_VERSION"),
        LocalizedText::ja_en("予定とホスト側ツール", "Schedules and host-side tools"),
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
    descriptor.hooks.push(HookSubscription {
        event: HookEvent::OnCompanionDeleted,
        kinds: Vec::new(),
        // A schedule that outlived its companion only fires into nothing, so
        // this hook never needs to block a turn.
        critical: false,
        priority: 100,
        timeout_ms: 10_000,
    });
    descriptor.tools.push(schedule_tool());
    descriptor
}

/// The head-pinned `schedule` tool: the dialogue head keeps it pinned to
/// manage the calling companion's schedules without blocking the turn.
///
/// A schedule the person asked for in the conversation is theirs, so it may
/// repeat, lie further ahead and be any number. One the companion makes on its
/// own is a self-schedule: one-shot, within 24 hours, and at most three active
/// per companion.
fn schedule_tool() -> ToolDef {
    ToolDef {
        name: SCHEDULE_TOOL.to_owned(),
        title: LocalizedText::ja_en("予定", "Schedule"),
        description: "List, create or cancel schedules. `run_at` takes one ISO 8601 instant \
            or a 5-field cron expression, read in the host timezone. A schedule the person \
            asked for is theirs: it may repeat, lie further ahead and be any number, and it \
            is not marked as the companion's own. One the companion makes on its own is a \
            self-schedule: one-shot, within 24 hours, and at most 3 active per companion. \
            A self-made turn cancels only the companion's own self-schedules; the person's \
            turn cancels any schedule of that companion."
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
                    "description": "The schedule id: create replaces this companion's own, delete removes it."
                },
                "title": { "type": "string" },
                "run_at": {
                    "type": "string",
                    "description": "One ISO 8601 instant or a 5-field cron expression in the host timezone. A self-schedule takes one instant within 24 hours."
                },
                "text": {
                    "type": "string",
                    "description": "The stimulus text delivered when the schedule fires."
                },
                "ttl_seconds": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "How long a missed firing stays deliverable. A self-schedule allows at most 24 hours."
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
        _settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.start_ticker(context).await })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.stop_ticker().await;
            Ok(())
        })
    }
}

impl Extension for HostToolsPlugin {
    /// Deletes every schedule bound to the deleted companion, a claimed firing
    /// included, so nothing is ever delivered to a companion that is gone.
    fn on_companion_deleted(
        &self,
        input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            // A deleted companion is not a reason to fail the deletion itself.
            let Ok(context) = self.context.get() else {
                return Ok(());
            };
            let deleted = schedule::delete_for_companion(&context, &input.companion_id).await?;
            if deleted > 0 {
                self.wake.notify_one();
            }
            Ok(())
        })
    }

    fn call_tool(&self, call: PluginToolCall) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
        Box::pin(async move {
            let context = self.context.get()?;
            let changes = call
                .arguments
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|action| action == "create" || action == "delete");
            let output = schedule::handle_tool_call(&context, &call, &self.create_gate).await?;
            if changes {
                self.wake.notify_one();
            }
            Ok(output)
        })
    }

    fn invoke_action(&self, action: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let context = self.context.get();
        let action = action.to_owned();
        let changes = action == schedule_actions::SAVE || action == schedule_actions::DELETE;
        Box::pin(async move {
            let context = context?;
            let value = schedule::invoke_action(&context, &action, params).await?;
            if changes {
                self.wake.notify_one();
            }
            Ok(value)
        })
    }
}
