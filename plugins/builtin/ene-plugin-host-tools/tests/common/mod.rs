#![allow(
    clippy::allow_attributes,
    dead_code,
    reason = "shared integration test helpers are used unevenly across test binaries"
)]

//! Helpers that drive `HostToolsPlugin` through its public contract: a fake host
//! in one IANA timezone, the plugin started with its ticker on or off, and one
//! clock a paused test can move.

use std::sync::Arc;
use std::time::Duration;

use ene_domain::id::CompanionId;
use ene_plugin_abi::host::{HostContext, HostPlugin};
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::NewSchedule;
use jiff::{SignedDuration, Timestamp};
use serde_json::Map;

pub(crate) use ene_plugin_abi::testing::FakeHost;

/// A fake host whose `host_timezone` answers `timezone`.
pub(crate) fn with_timezone(timezone: &str) -> Arc<FakeHost> {
    let host = FakeHost::new();
    host.set_timezone(timezone);
    Arc::new(host)
}

/// The plugin's callback surface for `host`.
pub(crate) fn dyn_context(host: &Arc<FakeHost>) -> Arc<dyn HostContext> {
    host.clone()
}

/// A one-shot schedule of `ene` that fires at `run_at`.
pub(crate) fn one_shot(id: &str, run_at: &str) -> NewSchedule {
    NewSchedule {
        id: Some(id.to_owned()),
        title: "standup".to_owned(),
        run_at: run_at.to_owned(),
        text: "It is standup time.".to_owned(),
        ttl_seconds: None,
        enabled: true,
        companion_id: Some(CompanionId::from("ene")),
        proactive: false,
    }
}

/// The same schedule with a delivery window of `ttl_seconds`.
pub(crate) fn with_ttl(mut schedule: NewSchedule, ttl_seconds: u64) -> NewSchedule {
    schedule.ttl_seconds = Some(ttl_seconds);
    schedule
}

/// A clock that follows the runtime's paused clock from `origin`, so a test moves
/// time without sleeping.
pub(crate) fn paused_clock(origin: Timestamp) -> impl Fn() -> Timestamp + Send + Sync + 'static {
    let start = tokio::time::Instant::now();
    move || {
        let elapsed = i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX);
        origin
            .checked_add(SignedDuration::from_nanos(elapsed))
            .unwrap_or(origin)
    }
}

/// Lets the plugin's own tasks run to their next yield point.
pub(crate) async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// A plugin initialized on `host` with its ticker off, so only a firing the test
/// asks for moves the schedules.
pub(crate) async fn initialized_plugin(host: &Arc<FakeHost>) -> anyhow::Result<HostToolsPlugin> {
    let plugin = HostToolsPlugin::detached();
    plugin.initialize(dyn_context(host), Map::new()).await?;
    Ok(plugin)
}

/// A plugin initialized on `host` with its ticker running.
pub(crate) async fn ticking_plugin(host: &Arc<FakeHost>) -> anyhow::Result<HostToolsPlugin> {
    let plugin = HostToolsPlugin::new();
    plugin.initialize(dyn_context(host), Map::new()).await?;
    Ok(plugin)
}

/// Waits until `condition` holds or `deadline` passes.
pub(crate) async fn wait_for(condition: impl Fn() -> bool, deadline: Duration) -> bool {
    let start = std::time::Instant::now();
    while !condition() {
        if start.elapsed() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    true
}
