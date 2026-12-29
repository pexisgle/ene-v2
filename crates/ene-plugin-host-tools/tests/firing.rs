//! The due-firing pass: one-shot schedules fire once and retire, repeating
//! crons advance in the host's timezone, expired TTL firings are skipped, and
//! every firing is a `schedule.due` stimulus with a deterministic id.

mod common;

use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusKind;
use ene_domain::types::Urgency;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::Timestamp;
use serde_json::{Value, json};

use common::MockHost;

fn ts(text: &str) -> anyhow::Result<Timestamp> {
    Ok(text.parse::<Timestamp>()?)
}

fn one_shot(id: &str, run_at: &str, ttl_seconds: Option<u64>) -> NewSchedule {
    NewSchedule {
        id: Some(id.to_owned()),
        title: "standup".to_owned(),
        run_at: run_at.to_owned(),
        text: "It is standup time.".to_owned(),
        ttl_seconds,
        enabled: true,
        companion_id: Some(CompanionId::from("ene")),
        proactive: false,
    }
}

fn cron(id: &str, run_at: &str, ttl_seconds: Option<u64>) -> NewSchedule {
    one_shot(id, run_at, ttl_seconds)
}

#[tokio::test]
async fn a_one_shot_schedule_fires_once_and_disables_itself() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    let saved = schedule::save_schedule(
        &context,
        one_shot("s1", "2026-01-16T09:00:00Z", None),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;
    assert_eq!(saved.next_run_at.as_deref(), Some("2026-01-16T09:00:00Z"));

    // Not yet due: nothing fires.
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T08:59:59Z")?).await?,
        0
    );
    assert_eq!(host.emitted().len(), 0);

    // Due: exactly one stimulus, shaped like the design says.
    let fire_at = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 1);
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 1);
    let stimulus = &emitted[0];
    assert_eq!(stimulus.id, format!("sched:s1:{fire_at}"));
    assert_eq!(stimulus.kind, StimulusKind::ScheduleDue);
    assert_eq!(stimulus.urgency, Urgency::Queue);
    assert_eq!(stimulus.target_companion_id, Some(CompanionId::from("ene")));
    assert_eq!(stimulus.text.as_deref(), Some("It is standup time."));
    assert_eq!(
        stimulus.metadata.get("label"),
        Some(&json!("予定：standup"))
    );
    assert_eq!(stimulus.metadata.get("schedule_id"), Some(&json!("s1")));

    // The record retired: disabled, no next firing, last firing recorded.
    let stored = host
        .stored("schedule/s1")
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["enabled"], json!(false));
    assert_eq!(stored["next_run_at"], Value::Null);
    assert_eq!(stored["last_fired_at"], json!(fire_at.to_string()));

    // It never fires again, however late the check runs.
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 0);
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-02-01T00:00:00Z")?).await?,
        0
    );
    assert_eq!(host.emitted().len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_repeating_cron_advances_to_its_next_occurrence() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        cron("c1", "0 9 * * *", None),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    let first = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, first).await?, 1);
    let stored = host
        .stored("schedule/c1")
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["enabled"], json!(true), "a cron stays enabled");
    assert_eq!(stored["next_run_at"], json!("2026-01-17T09:00:00Z"));
    assert_eq!(stored["last_fired_at"], json!("2026-01-16T09:00:00Z"));

    // The same instant never fires twice; the next occurrence does.
    assert_eq!(schedule::check_due_at(&context, first).await?, 0);
    let second = ts("2026-01-17T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, second).await?, 1);
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[0].id, format!("sched:c1:{first}"));
    assert_eq!(emitted[1].id, format!("sched:c1:{second}"));
    assert_ne!(emitted[0].id, emitted[1].id, "each firing has its own id");
    Ok(())
}

#[tokio::test]
async fn a_cron_fires_at_its_timezone_wall_clock() -> anyhow::Result<()> {
    // 09:00 in Asia/Tokyo is 00:00 UTC.
    let host = MockHost::with_timezone("Asia/Tokyo");
    let context = host.context();
    let saved = schedule::save_schedule(
        &context,
        cron("tokyo-cron", "0 9 * * *", None),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;
    assert_eq!(saved.next_run_at.as_deref(), Some("2026-01-16T00:00:00Z"));

    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-15T23:59:59Z")?).await?,
        0,
        "one second before 09:00 in Tokyo nothing fires"
    );
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T00:00:00Z")?).await?,
        1
    );
    assert_eq!(host.emitted().len(), 1);
    Ok(())
}

#[tokio::test]
async fn an_expired_one_shot_firing_is_skipped_and_retired() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        one_shot("ttl-1", "2026-01-16T09:00:00Z", Some(60)),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    // Two minutes late with a 60-second TTL: the firing has expired.
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:02:00Z")?).await?,
        0
    );
    assert!(
        host.emitted().is_empty(),
        "an expired firing is not emitted"
    );
    let stored = host
        .stored("schedule/ttl-1")
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["enabled"], json!(false));
    assert_eq!(stored["next_run_at"], Value::Null);
    assert_eq!(stored["last_fired_at"], Value::Null, "it never fired");
    Ok(())
}

#[tokio::test]
async fn an_expired_cron_firing_is_skipped_and_advanced() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        cron("ttl-cron", "0 9 * * *", Some(60)),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    // Two minutes late with a 60-second TTL: skip, and advance past now.
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:02:00Z")?).await?,
        0
    );
    assert_eq!(host.emitted().len(), 0);
    let stored = host
        .stored("schedule/ttl-cron")
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["enabled"], json!(true), "a cron stays enabled");
    assert_eq!(stored["next_run_at"], json!("2026-01-17T09:00:00Z"));
    Ok(())
}

#[tokio::test]
async fn a_firing_within_its_ttl_still_fires() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        one_shot("ttl-2", "2026-01-16T09:00:00Z", Some(3600)),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:02:00Z")?).await?,
        1,
        "two minutes late is within the one-hour TTL"
    );
    assert_eq!(host.emitted().len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_disabled_schedule_never_fires() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        NewSchedule {
            enabled: false,
            ..one_shot("off-1", "2026-01-16T09:00:00Z", None)
        },
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-17T09:00:00Z")?).await?,
        0
    );
    assert_eq!(host.emitted().len(), 0);
    Ok(())
}

#[tokio::test]
async fn the_plugin_exposes_a_deterministic_check_due_at() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = common::initialized_plugin(&host).await?;
    schedule::save_schedule(
        &host.context(),
        one_shot("past-1", "2020-01-01T00:00:00Z", None),
        ts("2019-12-31T00:00:00Z")?,
    )
    .await?;

    assert_eq!(plugin.check_due_at(ts("2020-01-02T00:00:00Z")?).await?, 1);
    assert_eq!(host.emitted().len(), 1);
    assert_eq!(plugin.check_due_at(ts("2020-01-02T00:00:00Z")?).await?, 0);
    Ok(())
}
