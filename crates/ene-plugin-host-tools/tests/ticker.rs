//! The background ticker: it fires what is due, sleeps until the due time,
//! wakes as soon as a save moves a record, keeps exactly one ticker across
//! `initialize` and `shutdown`, stops on shutdown, and retries a firing that
//! could not be delivered after a short wait instead of spinning.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ene_plugin_abi::host::HostPlugin;
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, json};

use common::{dyn_context, paused_clock, settle, wait_for, with_timezone};

/// A one-shot schedule due `millis` milliseconds from now (negative: in the
/// past).
fn due_in(id: &str, millis: i64) -> anyhow::Result<NewSchedule> {
    Ok(NewSchedule {
        run_at: Timestamp::now()
            .checked_add(SignedDuration::from_millis(millis))?
            .to_string(),
        text: "the ticker fired".to_owned(),
        ..common::one_shot(id, "")
    })
}

#[tokio::test]
async fn the_ticker_fires_a_due_schedule_and_shutdown_stops_it() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    // Due one second in the past, so the first pass fires it.
    schedule::save_schedule(
        &dyn_context(&host),
        due_in("tick-1", -1_000)?,
        Timestamp::now(),
    )
    .await?;

    let plugin = common::ticking_plugin(&host).await?;
    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "the ticker never fired the due schedule"
    );
    assert_eq!(host.emitted().len(), 1);
    assert!(host.emitted()[0].id.starts_with("sched:tick-1:"));
    assert!(
        host.get("schedule/tick-1").is_none(),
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
async fn a_saved_schedule_wakes_the_ticker_without_waiting_for_the_recheck() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    // Nothing is due, so the ticker sleeps for its ten-minute safety re-check.
    let plugin = common::ticking_plugin(&host).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(host.emitted().is_empty(), "nothing was due yet");

    plugin
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))?
        .invoke_action(
            "schedule.save",
            json!({ "id": "woken", "title": "woken", "text": "saved a moment ago", "enabled": true,
                    "run_at": Timestamp::now().checked_sub(SignedDuration::from_secs(1))?.to_string() }),
        )
        .await?;

    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "a save must wake the ticker instead of waiting for the re-check"
    );
    assert_eq!(host.emitted().len(), 1);
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn restarting_leaves_exactly_one_ticker() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = HostToolsPlugin::new();
    // Two concurrent initializes must not leave two tickers either.
    let (first, second) = tokio::join!(
        plugin.initialize(dyn_context(&host), Map::new()),
        plugin.initialize(dyn_context(&host), Map::new()),
    );
    first?;
    second?;

    schedule::save_schedule(
        &dyn_context(&host),
        due_in("tick-2", -1_000)?,
        Timestamp::now(),
    )
    .await?;
    assert!(
        wait_for(|| !host.emitted().is_empty(), Duration::from_secs(5)).await,
        "the surviving ticker never fired"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        host.emitted().len(),
        1,
        "only one ticker may fire a schedule"
    );

    // A shutdown and a new initialize leave one ticker too.
    plugin.shutdown().await?;
    schedule::save_schedule(
        &dyn_context(&host),
        due_in("tick-3", -1_000)?,
        Timestamp::now(),
    )
    .await?;
    plugin.initialize(dyn_context(&host), Map::new()).await?;
    assert!(
        wait_for(|| host.emitted().len() == 2, Duration::from_secs(5)).await,
        "the ticker after the restart never fired: {:?}",
        host.emitted()
            .iter()
            .map(|stimulus| stimulus.id.clone())
            .collect::<Vec<_>>()
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.emitted().len(), 2);
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_deleted_schedule_never_fires() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    schedule::save_schedule(
        &dyn_context(&host),
        due_in("tick-4", 300)?,
        Timestamp::now(),
    )
    .await?;
    let plugin = common::ticking_plugin(&host).await?;

    // The person cancels it, which wakes the ticker as a save does.
    plugin
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))?
        .invoke_action("schedule.delete", json!({ "id": "tick-4" }))
        .await?;

    // Well past its time, and no stimulus arrives.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(host.emitted().is_empty(), "{:?}", host.emitted());
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_detached_plugin_drives_its_schedules_by_hand() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    // A plugin that was never initialized has no host to reach.
    let plugin = HostToolsPlugin::new();
    plugin.shutdown().await?;
    assert!(
        plugin.check_due_at(Timestamp::now()).await.is_err(),
        "an uninitialized plugin has no host context"
    );

    let plugin = common::initialized_plugin(&host).await?;
    schedule::save_schedule(
        &dyn_context(&host),
        due_in("tick-5", -1_000)?,
        Timestamp::now(),
    )
    .await?;

    // No ticker runs, so only the caller's own due pass fires anything.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        host.emitted().is_empty(),
        "a detached plugin starts no ticker"
    );
    assert_eq!(plugin.check_due_at(Timestamp::now()).await?, 1);
    plugin.shutdown().await?;
    assert!(
        plugin.check_due_at(Timestamp::now()).await.is_err(),
        "shutdown lets go of the host context"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_ticker_sleeps_until_the_due_time() -> anyhow::Result<()> {
    // Time moves only when the test advances it, so nothing here really sleeps.
    let origin: Timestamp = "2026-01-15T12:00:00Z".parse()?;
    let host = with_timezone("UTC");
    schedule::save_schedule(
        &dyn_context(&host),
        NewSchedule {
            run_at: "2026-01-15T12:30:00Z".to_owned(),
            ..common::one_shot("half-past", "")
        },
        origin,
    )
    .await?;

    let plugin = HostToolsPlugin::with_clock(paused_clock(origin));
    plugin.initialize(dyn_context(&host), Map::new()).await?;
    settle().await;
    assert!(host.emitted().is_empty(), "nothing fires before its time");

    tokio::time::advance(Duration::from_secs(29 * 60)).await;
    settle().await;
    assert!(
        host.emitted().is_empty(),
        "twenty-nine minutes later is still too early"
    );

    tokio::time::advance(Duration::from_secs(2 * 60)).await;
    settle().await;
    assert_eq!(
        host.emitted().len(),
        1,
        "the ticker fires once its own clock reached the due time"
    );
    plugin.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_firing_that_cannot_be_delivered_is_retried_and_delays_no_other() -> anyhow::Result<()> {
    let origin: Timestamp = "2026-01-15T12:00:00Z".parse()?;
    let host = with_timezone("UTC");
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = attempts.clone();
    host.on_emit(move |stimulus| {
        if stimulus.id.starts_with("sched:stuck:") {
            counted.fetch_add(1, Ordering::SeqCst);
            return Err(anyhow::anyhow!("the host takes no stimulus now"));
        }
        Ok(())
    });
    for (id, run_at) in [
        ("stuck", "2026-01-15T11:59:59Z"),
        ("on-time", "2026-01-15T12:03:00Z"),
    ] {
        schedule::save_schedule(&dyn_context(&host), common::one_shot(id, run_at), origin).await?;
    }

    let plugin = HostToolsPlugin::with_clock(paused_clock(origin));
    plugin.initialize(dyn_context(&host), Map::new()).await?;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "a failure must not spin"
    );
    tokio::time::sleep(Duration::from_secs(25)).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2, "it is tried again soon");

    tokio::time::sleep(Duration::from_secs(150)).await;
    assert_eq!(
        host.emitted().len(),
        1,
        "the other schedule still fires on time"
    );
    plugin.shutdown().await?;
    Ok(())
}
