//! The background ticker: it fires a due schedule on its own, `initialize`
//! replaces a previous ticker, the `poll_interval_seconds` setting overrides
//! the tick interval, and `shutdown` stops the ticker cleanly.

mod common;

use std::time::{Duration, Instant};

use ene_plugin_abi::host::HostPlugin;
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, json};

use common::MockHost;

/// A one-shot schedule due `seconds` from now (negative: in the past).
fn due_in(id: &str, seconds: i64) -> anyhow::Result<NewSchedule> {
    Ok(NewSchedule {
        id: Some(id.to_owned()),
        title: "ticker test".to_owned(),
        run_at: Timestamp::now()
            .checked_add(SignedDuration::from_secs(seconds))?
            .to_string(),
        text: "the ticker fired".to_owned(),
        ttl_seconds: None,
        enabled: true,
        companion_id: None,
        proactive: false,
    })
}

/// Waits until `condition` holds or the deadline passes.
async fn wait_for(condition: impl Fn() -> bool, deadline: Duration) -> bool {
    let start = Instant::now();
    while !condition() {
        if start.elapsed() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

#[tokio::test]
async fn the_ticker_fires_a_due_schedule_and_shutdown_stops_it() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    // Due one second in the past, so the first tick fires it.
    schedule::save_schedule(&host.context(), due_in("tick-1", -1)?, Timestamp::now()).await?;

    let plugin = HostToolsPlugin::with_tick_interval(Duration::from_millis(50));
    plugin.initialize(host.context(), Map::new()).await?;

    let fired = wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await;
    assert!(fired, "the ticker never fired the due schedule");
    assert_eq!(host.emitted().len(), 1);
    assert!(host.emitted()[0].id.starts_with("sched:tick-1:"));

    // The record retired, so later ticks find nothing new.
    let stored = host
        .stored("schedule/tick-1")
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["enabled"], json!(false));

    plugin.shutdown().await?;
    let emitted = host.emitted().len();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        host.emitted().len(),
        emitted,
        "no stimulus may arrive after shutdown"
    );
    Ok(())
}

#[tokio::test]
async fn initialize_replaces_a_previous_ticker() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    schedule::save_schedule(&host.context(), due_in("tick-2", -1)?, Timestamp::now()).await?;

    let plugin = HostToolsPlugin::with_tick_interval(Duration::from_millis(50));
    plugin.initialize(host.context(), Map::new()).await?;
    // The second initialize cancels the first ticker before its first tick.
    plugin.initialize(host.context(), Map::new()).await?;

    let fired = wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await;
    assert!(fired, "the replacement ticker never fired");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        host.emitted().len(),
        1,
        "only one ticker may fire the schedule: {:?}",
        host.emitted()
            .iter()
            .map(|stimulus| stimulus.id.clone())
            .collect::<Vec<_>>()
    );
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn the_poll_interval_setting_overrides_the_tick_interval() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    schedule::save_schedule(&host.context(), due_in("tick-3", -1)?, Timestamp::now()).await?;

    // A plugin whose own tick is an hour, but the setting says 50ms.
    let plugin = HostToolsPlugin::with_tick_interval(Duration::from_secs(3600));
    let mut settings = Map::new();
    settings.insert("poll_interval_seconds".to_owned(), json!(0.05));
    plugin.initialize(host.context(), settings).await?;

    let fired = wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await;
    assert!(fired, "the setting's interval never fired the schedule");
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn shutdown_without_initialize_is_a_no_op() -> anyhow::Result<()> {
    let plugin = HostToolsPlugin::new();
    plugin.shutdown().await?;
    assert!(
        plugin.check_due_at(Timestamp::now()).await.is_err(),
        "an uninitialized plugin has no host context"
    );
    Ok(())
}

#[tokio::test]
async fn two_concurrent_initializes_leave_one_ticker() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    schedule::save_schedule(&host.context(), due_in("tick-4", -1)?, Timestamp::now()).await?;

    let plugin = HostToolsPlugin::with_tick_interval(Duration::from_millis(50));
    let (first, second) = tokio::join!(
        plugin.initialize(host.context(), Map::new()),
        plugin.initialize(host.context(), Map::new()),
    );
    first?;
    second?;

    let fired = wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await;
    assert!(fired, "the surviving ticker never fired");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        host.emitted().len(),
        1,
        "two concurrent initializes must not leave two tickers: {:?}",
        host.emitted()
            .iter()
            .map(|stimulus| stimulus.id.clone())
            .collect::<Vec<_>>()
    );
    plugin.shutdown().await?;
    Ok(())
}
