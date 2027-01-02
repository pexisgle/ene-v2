//! The plugin itself: the [`HostPlugin`] factory, the [`HostToolsSession`] it
//! starts, the [`Extension`] and [`SessionControl`] impls, the descriptor the
//! host registers, and the head-pinned `schedule` tool.

use std::sync::Arc;
use std::time::Duration;

use ene_domain::id::PluginId;
use ene_domain::types::{LocalizedText, Risk, ToolDef, ToolExposure};
use ene_plugin_abi::actions::{SCHEDULE_V1, schedule_actions};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, PluginDescriptor};
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, ToolCallOutput};
use ene_plugin_abi::host::{
    ActionRpcError, Extension, HostContext, HostPlugin, PluginToolCall, RpcError, SessionControl,
    SessionExports,
};
use jiff::Timestamp;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::schedule;
use crate::ticker::{TickerTask, spawn_ticker, stop_locked};

/// The plugin id every declaration and storage namespace uses.
pub const PLUGIN_ID: &str = "ene.host-tools";

/// The name of the head-pinned schedule tool.
pub const SCHEDULE_TOOL: &str = "schedule";

/// The longest the ticker sleeps without looking again, so a clock change or a
/// suspended machine is noticed.
pub const SAFETY_RECHECK: Duration = Duration::from_secs(10 * 60);

/// The clock the ticker reads: the system time, or a test's own.
#[derive(Clone)]
pub(crate) struct Clock(Arc<dyn Fn() -> Timestamp + Send + Sync>);

impl Clock {
    /// The current instant.
    pub(crate) fn now(&self) -> Timestamp {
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
/// A thin factory: it holds only what a session is started with — the clock the
/// ticker reads and whether the ticker runs at all — and starts a fresh
/// [`HostToolsSession`] every time the host enables it, so a session that ends
/// takes its ticker with it.
#[derive(Debug)]
pub struct HostToolsPlugin {
    clock: Clock,
    /// Whether a started session runs its ticker.
    ticker_enabled: bool,
}

impl Default for HostToolsPlugin {
    fn default() -> Self {
        Self {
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

    /// The same plugin without its ticker, for a caller that drives
    /// [`HostToolsSession::check_due_at`] itself.
    pub fn detached() -> Self {
        Self {
            ticker_enabled: false,
            ..Self::default()
        }
    }

    /// The same plugin reading `clock`, so a test moves time without waiting.
    pub fn with_clock(clock: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        Self {
            clock: Clock(Arc::new(clock)),
            ..Self::default()
        }
    }

    /// The declaration the host registers.
    pub fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    /// Starts one session around `host`, the same way [`HostPlugin::start`]
    /// does, so a test drives the session itself instead of the wire.
    #[must_use]
    pub fn start_session(&self, host: HostContext) -> Arc<HostToolsSession> {
        HostToolsSession::new(host, self.clock.clone(), self.ticker_enabled)
    }
}

impl HostPlugin for HostToolsPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn start(
        &self,
        context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        let session = self.start_session(context);
        std::future::ready(Ok(SessionExports::new()
            .extension(Arc::clone(&session))
            .shutdown(session)))
    }
}

/// One started session: the host surface it reaches, the ticker that turns due
/// schedules into stimuli, and the gate that keeps two concurrent self-schedule
/// creates from both finding room for a third.
#[derive(Debug)]
pub struct HostToolsSession {
    host: HostContext,
    ticker: std::sync::Mutex<Option<TickerTask>>,
    /// Wakes the ticker after a save or delete, without waiting for the re-check.
    wake: Arc<Notify>,
    create_gate: Mutex<()>,
    clock: Clock,
}

impl HostToolsSession {
    /// A session around `host`, with the ticker running when `ticker_enabled`.
    fn new(host: HostContext, clock: Clock, ticker_enabled: bool) -> Arc<Self> {
        let session = Arc::new(Self {
            host,
            ticker: std::sync::Mutex::new(None),
            wake: Arc::new(Notify::new()),
            create_gate: Mutex::new(()),
            clock,
        });
        if ticker_enabled {
            session.start_ticker();
        }
        session
    }

    /// Fires every schedule due by `now`: the ticker's own entry.
    pub async fn check_due_at(&self, now: Timestamp) -> anyhow::Result<usize> {
        schedule::check_due_at(&self.host, now).await
    }

    /// Starts the ticker, unless one is already running. Called once, while the
    /// session is still being built, so the slot is never contended.
    fn start_ticker(&self) {
        let mut ticker = self
            .ticker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ticker.is_some() {
            return;
        }
        let cancel = CancellationToken::new();
        let join = spawn_ticker(
            self.host.clone(),
            Arc::clone(&self.wake),
            self.clock.clone(),
            cancel.clone(),
        );
        *ticker = Some(TickerTask { cancel, join });
    }

    /// Takes the ticker out of its slot, so `stop_locked` can cancel it and
    /// await its exit without holding the lock across the await.
    fn take_ticker(&self) -> Option<TickerTask> {
        self.ticker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl Drop for HostToolsSession {
    /// Safety net for a session dropped without [`SessionControl::shutdown`]:
    /// cancel the ticker's token without blocking — the task exits at its next
    /// select point — so no orphan ticker outlives the session.
    fn drop(&mut self) {
        let ticker = self
            .ticker
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(task) = ticker.take() {
            task.cancel.cancel();
        }
    }
}

impl SessionControl for HostToolsSession {
    /// Cancels the ticker and awaits its exit, so no orphan task remains.
    async fn shutdown(&self) -> Result<(), RpcError> {
        let mut ticker = self.take_ticker();
        stop_locked(&mut ticker).await;
        Ok(())
    }
}

impl Extension for HostToolsSession {
    /// Deletes every schedule bound to the deleted companion.
    async fn on_companion_deleted(&self, input: OnCompanionDeletedInput) -> Result<(), RpcError> {
        // A deleted companion is not a reason to fail the deletion itself.
        if schedule::delete_for_companion(&self.host, &input.companion_id).await? > 0 {
            self.wake.notify_one();
        }
        Ok(())
    }

    async fn call_tool(&self, call: PluginToolCall) -> Result<ToolCallOutput, RpcError> {
        // A create or a cancel moves the records the ticker waits on.
        let changes = matches!(
            call.arguments.get("action").and_then(Value::as_str),
            Some("create" | "delete")
        );
        let output = schedule::handle_tool_call(&self.host, &call, &self.create_gate).await?;
        if changes {
            self.wake.notify_one();
        }
        Ok(output)
    }

    async fn invoke_action(&self, action: String, params: Value) -> Result<Value, ActionRpcError> {
        let changes = action == schedule_actions::SAVE || action == schedule_actions::DELETE;
        let value = schedule::invoke_action(&self.host, &action, params).await?;
        if changes {
            self.wake.notify_one();
        }
        Ok(value)
    }
}

/// The descriptor the host registers: the `schedule.v1` actions, the head-pinned
/// tool and the hook a deleted companion needs.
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
    // A schedule that outlived its companion only fires into nothing, so this
    // hook never needs to block a turn.
    descriptor.hooks.push(HookSubscription::advisory(
        HookEvent::OnCompanionDeleted,
        10_000,
    ));
    descriptor.tools.push(schedule_tool());
    descriptor
}

/// The head-pinned `schedule` tool: pinned, so it never blocks a turn.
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
