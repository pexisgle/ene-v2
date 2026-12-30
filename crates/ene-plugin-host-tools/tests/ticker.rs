//! The background ticker: it fires what is due, sleeps until the earliest due or
//! retry time with a safety re-check, wakes as soon as a save or delete moves a
//! record, keeps exactly one ticker across `initialize` and `shutdown`, and
//! resumes a firing a crash left in flight.

mod common;

use std::time::Duration;

use ene_plugin_abi::host::HostPlugin;
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, json};

use common::{MockHost, wait_for};

/// A one-shot schedule due `millis` milliseconds from now (negative: in the
/// past).
fn due_in(id: &str, millis: i64) -> anyhow::Result<NewSchedule> {
    Ok(NewSchedule {
        id: Some(id.to_owned()),
        title: "ticker test".to_owned(),
        run_at: Timestamp::now()
            .checked_add(SignedDuration::from_millis(millis))?
            .to_string(),
        text: "the ticker fired".to_owned(),
        ttl_seconds: None,
        enabled: true,
        companion_id: None,
        proactive: false,
    })
}

#[tokio::test]
async fn the_ticker_fires_a_due_schedule_and_shutdown_stops_it() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    // Due one second in the past, so the first pass fires it.
    schedule::save_schedule(&host.context(), due_in("tick-1", -1_000)?, Timestamp::now()).await?;

    let plugin = common::ticking_plugin(&host).await?;
    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "the ticker never fired the due schedule"
    );
    assert_eq!(host.emitted().len(), 1);
    assert!(host.emitted()[0].id.starts_with("sched:tick-1:"));

    // The firing retired, so later passes find nothing new.
    assert!(
        host.stored("schedule/tick-1").is_none(),
        "the fired one-shot is deleted: {:?}",
        host.keys()
    );

    plugin.shutdown().await?;
    let emitted = host.emitted().len();
    tokio::time::sleep(Duration::from_millis(100)).await;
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
    schedule::save_schedule(&host.context(), due_in("tick-2", -1_000)?, Timestamp::now()).await?;

    let plugin = HostToolsPlugin::new();
    plugin.initialize(host.context(), Map::new()).await?;
    plugin.initialize(host.context(), Map::new()).await?;

    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "the replacement ticker never fired"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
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
async fn two_concurrent_initializes_leave_one_ticker() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    schedule::save_schedule(&host.context(), due_in("tick-4", -1_000)?, Timestamp::now()).await?;

    let plugin = HostToolsPlugin::new();
    let (first, second) = tokio::join!(
        plugin.initialize(host.context(), Map::new()),
        plugin.initialize(host.context(), Map::new()),
    );
    first?;
    second?;

    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "the surviving ticker never fired"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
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

#[tokio::test]
async fn a_saved_schedule_wakes_the_ticker_without_waiting_for_the_recheck() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    // Nothing is due, so the ticker sleeps for its ten-minute safety re-check.
    let plugin = common::ticking_plugin(&host).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(host.emitted().is_empty(), "nothing was due yet");

    // A save that lands a due schedule must be picked up at once.
    let extension = plugin
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))?;
    extension
        .invoke_action(
            "schedule.save",
            json!({
                "id": "woken",
                "title": "woken",
                "run_at": Timestamp::now()
                    .checked_sub(SignedDuration::from_secs(1))?
                    .to_string(),
                "text": "saved a moment ago",
                "enabled": true
            }),
        )
        .await?;

    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "a save must wake the ticker instead of waiting for the ten-minute re-check"
    );
    assert_eq!(host.emitted().len(), 1);
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_deleted_schedule_never_fires() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    // Due in a moment: the ticker is about to reach it.
    schedule::save_schedule(&host.context(), due_in("tick-5", 300)?, Timestamp::now()).await?;
    let plugin = common::ticking_plugin(&host).await?;
    let extension = plugin
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))?;

    // The person cancels it, which wakes the ticker as a save does.
    extension
        .invoke_action("schedule.delete", json!({ "id": "tick-5" }))
        .await?;
    assert!(
        host.stored("schedule/tick-5").is_none(),
        "the delete took effect"
    );

    // Well past its time, and no stimulus arrives.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(host.emitted().is_empty(), "{:?}", host.emitted());
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_ticker_sleeps_until_the_earliest_due_time() -> anyhow::Result<()> {
    // A plugin clock driven by the runtime's own paused clock: time moves only
    // when the test advances it, so nothing here really sleeps.
    let origin: Timestamp = "2026-01-15T12:00:00Z".parse()?;
    let start = tokio::time::Instant::now();
    let clock = move || {
        let elapsed = i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX);
        origin
            .checked_add(SignedDuration::from_nanos(elapsed))
            .unwrap_or(origin)
    };

    let host = MockHost::with_timezone("UTC");
    schedule::save_schedule(
        &host.context(),
        NewSchedule {
            id: Some("half-past".to_owned()),
            title: "half past".to_owned(),
            run_at: "2026-01-15T12:30:00Z".to_owned(),
            text: "half past twelve".to_owned(),
            ttl_seconds: None,
            enabled: true,
            companion_id: None,
            proactive: false,
        },
        origin,
    )
    .await?;

    let plugin = HostToolsPlugin::with_clock(clock);
    plugin.initialize(host.context(), Map::new()).await?;
    // Let the first pass run and the ticker go to sleep.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(host.emitted().is_empty(), "nothing fires before its time");

    tokio::time::advance(Duration::from_secs(29 * 60)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        host.emitted().is_empty(),
        "twenty-nine minutes later is still too early"
    );

    tokio::time::advance(Duration::from_secs(2 * 60)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        host.emitted().len(),
        1,
        "the ticker fires once its own clock reached the due time"
    );
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn shutdown_then_initialize_leaves_one_ticker() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    schedule::save_schedule(&host.context(), due_in("tick-7", -1_000)?, Timestamp::now()).await?;

    let plugin = HostToolsPlugin::new();
    plugin.initialize(host.context(), Map::new()).await?;
    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "the first ticker never fired"
    );
    plugin.shutdown().await?;

    schedule::save_schedule(&host.context(), due_in("tick-8", -1_000)?, Timestamp::now()).await?;
    plugin.initialize(host.context(), Map::new()).await?;
    assert!(
        wait_for(|| host.emitted().len() == 2, Duration::from_secs(5)).await,
        "the ticker after the restart never fired: {:?}",
        host.emitted()
            .iter()
            .map(|stimulus| stimulus.id.clone())
            .collect::<Vec<_>>()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        host.emitted().len(),
        2,
        "a shutdown and a new initialize leave exactly one ticker"
    );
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
async fn a_detached_plugin_drives_its_schedules_by_hand() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = common::initialized_plugin(&host).await?;
    schedule::save_schedule(&host.context(), due_in("tick-6", -1_000)?, Timestamp::now()).await?;

    // No ticker runs, so only the caller's own due pass fires anything.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        host.emitted().is_empty(),
        "a detached plugin starts no ticker"
    );
    assert_eq!(plugin.check_due_at(Timestamp::now()).await?, 1);
    assert_eq!(host.emitted().len(), 1);
    plugin.shutdown().await?;
    assert!(
        plugin.check_due_at(Timestamp::now()).await.is_err(),
        "shutdown lets go of the host context"
    );
    Ok(())
}
