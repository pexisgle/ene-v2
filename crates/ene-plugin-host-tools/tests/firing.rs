//! The due-firing pass: a firing is claimed before it is emitted, a one-shot is
//! deleted once it fired, a repeating cron advances in the host's timezone and
//! collapses missed occurrences, expired firings are skipped, and a schedule the
//! person deleted or edited while it fired keeps that change. A failed emit is
//! retried on a doubling delay and dropped once its window has passed.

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

/// The stored record of `id`, or an error when it is gone.
fn stored(host: &MockHost, id: &str) -> anyhow::Result<Value> {
    host.stored(&format!("schedule/{id}"))
        .ok_or_else(|| anyhow::anyhow!("the schedule `{id}` is not stored"))
}

#[tokio::test]
async fn a_one_shot_schedule_fires_once_and_is_deleted() -> anyhow::Result<()> {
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

    // A fired one-shot is deleted, not kept around disabled.
    assert!(
        host.stored("schedule/s1").is_none(),
        "a fired one-shot is deleted: {:?}",
        host.keys()
    );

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
    let kept = stored(&host, "c1")?;
    assert_eq!(kept["enabled"], json!(true), "a cron stays enabled");
    assert_eq!(kept["next_run_at"], json!("2026-01-17T09:00:00Z"));
    assert_eq!(kept["last_fired_at"], json!("2026-01-16T09:00:00Z"));
    assert_eq!(
        kept["inflight"],
        Value::Null,
        "the delivered firing is forgotten"
    );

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
async fn missed_repeats_collapse_into_the_latest_one() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        cron("daily", "0 9 * * *", None),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    // The host was off for three mornings: one firing, for the latest 09:00.
    let now = ts("2026-01-18T12:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, now).await?, 1);
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 1, "the three missed mornings are one firing");
    assert_eq!(
        emitted[0].id,
        format!("sched:daily:{}", ts("2026-01-18T09:00:00Z")?)
    );
    assert_eq!(
        stored(&host, "daily")?["next_run_at"],
        json!("2026-01-19T09:00:00Z"),
        "the record moves on to the next occurrence after now"
    );
    Ok(())
}

#[tokio::test]
async fn an_expired_one_shot_firing_is_skipped_and_deleted() -> anyhow::Result<()> {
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
    assert!(
        host.stored("schedule/ttl-1").is_none(),
        "the one-shot it belonged to is gone too: {:?}",
        host.keys()
    );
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
    let kept = stored(&host, "ttl-cron")?;
    assert_eq!(kept["enabled"], json!(true), "a cron stays enabled");
    assert_eq!(kept["next_run_at"], json!("2026-01-17T09:00:00Z"));
    assert_eq!(kept["inflight"], Value::Null);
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
async fn a_stimulus_carries_the_expiry_and_the_proactive_mark() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    // The companion's own: a 24-hour window it never named, and the mark.
    schedule::save_schedule(
        &context,
        NewSchedule {
            proactive: true,
            ..one_shot("self", "2026-01-16T09:00:00Z", None)
        },
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;
    // The person's own, with an explicit TTL.
    schedule::save_schedule(
        &context,
        one_shot("person", "2026-01-16T09:00:00Z", Some(600)),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;
    // The person's own, with no window at all.
    schedule::save_schedule(
        &context,
        one_shot("person-open", "2026-01-16T09:00:00Z", None),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    let fire_at = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 3);
    let emitted = host.emitted();
    let of = |id: &str| {
        emitted
            .iter()
            .find(|stimulus| stimulus.metadata.get("schedule_id") == Some(&json!(id)))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no stimulus for `{id}`"))
    };

    let own = of("self")?;
    assert_eq!(own.metadata.get("proactive"), Some(&json!(true)));
    assert_eq!(
        own.expires_at.as_deref(),
        Some("2026-01-17T09:00:00Z"),
        "a proactive firing expires after its default 24 hours"
    );

    let timed = of("person")?;
    assert_eq!(
        timed.metadata.get("proactive"),
        None,
        "the person's schedule is not marked as the companion's own"
    );
    assert_eq!(timed.expires_at.as_deref(), Some("2026-01-16T09:10:00Z"));

    let open = of("person-open")?;
    assert_eq!(
        open.expires_at, None,
        "a schedule the person left without a window has none"
    );
    Ok(())
}

#[tokio::test]
async fn a_schedule_deleted_while_it_fires_stays_deleted() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        one_shot("gone", "2026-01-16T09:00:00Z", None),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    // The person deletes it at the instant it fires.
    let person = host.clone();
    host.on_emit(move |_| {
        person.remove("schedule/gone");
        Ok(())
    });

    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:00:00Z")?).await?,
        1,
        "the firing that was already claimed is delivered"
    );
    assert!(
        host.stored("schedule/gone").is_none(),
        "a schedule deleted during its firing never comes back: {:?}",
        host.keys()
    );
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T10:00:00Z")?).await?,
        0
    );
    assert_eq!(host.emitted().len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_schedule_edited_while_it_fires_keeps_the_edit() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        one_shot("edited", "2026-01-16T09:00:00Z", None),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    // The person moves it later at the instant it fires.
    let person = host.clone();
    host.on_emit(move |_| {
        person.put(
            "schedule/edited",
            json!({
                "id": "edited",
                "title": "moved",
                "run_at": "2026-01-16T18:00:00Z",
                "text": "the edited words",
                "enabled": true,
                "created_at": "2026-01-15T12:00:00Z",
                "companion_id": "ene",
                "is_one_shot": true,
                "proactive": false,
                "next_run_at": "2026-01-16T18:00:00Z",
                "last_fired_at": null
            }),
        );
        Ok(())
    });

    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:00:00Z")?).await?,
        1
    );
    let kept = stored(&host, "edited")?;
    assert_eq!(kept["title"], json!("moved"), "the edit is not undone");
    assert_eq!(kept["text"], json!("the edited words"));
    assert_eq!(kept["next_run_at"], json!("2026-01-16T18:00:00Z"));

    // The edited firing is the one that fires, at the time the person chose.
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T17:00:00Z")?).await?,
        0
    );
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T18:00:00Z")?).await?,
        1
    );
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[1].text.as_deref(), Some("the edited words"));
    Ok(())
}

#[tokio::test]
async fn a_failed_emit_is_retried_and_dropped_within_its_window() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    // Two minutes of window: 30 s, then 60 s, then the next try would be past it.
    schedule::save_schedule(
        &context,
        one_shot("missing", "2026-01-16T09:00:00Z", Some(120)),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;
    host.refuse_emit("no such companion: ene");

    let mut now = ts("2026-01-16T09:00:00Z")?;
    let mut passes = 0;
    loop {
        schedule::check_due_at(&context, now).await?;
        passes += 1;
        assert!(passes <= 8, "the retry never ended after {passes} passes");
        let Some(record) = host.stored("schedule/missing") else {
            break;
        };
        let retry_at = record["inflight"]["retry_at"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("the failed firing kept no retry time: {record}"))?;
        now = retry_at.parse()?;
    }
    assert!(
        host.emitted().is_empty(),
        "a refused firing is never recorded as delivered"
    );
    assert_eq!(
        passes, 3,
        "a 30 s delay doubling past a two-minute window ends it in three passes"
    );

    // Nothing was left behind for the next tick.
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T12:00:00Z")?).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_repeating_firing_keeps_its_next_occurrence_while_it_retries() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    schedule::save_schedule(
        &context,
        cron("daily", "0 9 * * *", Some(3600)),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;
    host.refuse_emit("no such companion: ene");

    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:00:00Z")?).await?,
        0
    );
    let retrying = stored(&host, "daily")?;
    assert_eq!(
        retrying["next_run_at"],
        json!("2026-01-17T09:00:00Z"),
        "the repeat keeps its next occurrence while the missed one retries"
    );
    assert_eq!(
        retrying["inflight"]["scheduled_at"],
        json!("2026-01-16T09:00:00Z")
    );

    // The retry delivers the same firing, with the same id.
    host.accept_emit();
    let retry_at: Timestamp = retrying["inflight"]["retry_at"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no retry time"))?
        .parse()?;
    assert_eq!(schedule::check_due_at(&context, retry_at).await?, 1);
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].id, "sched:daily:2026-01-16T09:00:00Z");
    assert_eq!(
        stored(&host, "daily")?["next_run_at"],
        json!("2026-01-17T09:00:00Z")
    );
    Ok(())
}

#[tokio::test]
async fn a_restart_resumes_the_firing_a_crash_left_in_flight() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    // The record a claim wrote just before the host stopped: the firing is
    // marked in flight, no retry time yet, and the one-shot has no next firing.
    host.put(
        "schedule/crashed",
        json!({
            "id": "crashed",
            "title": "half done",
            "run_at": "2026-01-16T09:00:00Z",
            "text": "deliver me once",
            "enabled": true,
            "created_at": "2026-01-15T12:00:00Z",
            "companion_id": "ene",
            "is_one_shot": true,
            "proactive": true,
            "next_run_at": null,
            "last_fired_at": null,
            "inflight": { "scheduled_at": "2026-01-16T09:00:00Z", "attempts": 0 }
        }),
    );

    let context = host.context();
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:00:30Z")?).await?,
        1,
        "the firing survives the crash between the claim and the emit"
    );
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].id, "sched:crashed:2026-01-16T09:00:00Z");
    assert_eq!(emitted[0].text.as_deref(), Some("deliver me once"));
    assert!(
        host.stored("schedule/crashed").is_none(),
        "the delivered one-shot is deleted: {:?}",
        host.keys()
    );

    // A second restart finds nothing left to deliver.
    assert_eq!(
        schedule::check_due_at(&context, ts("2026-01-16T09:05:00Z")?).await?,
        0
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
    assert!(
        host.stored("schedule/off-1").is_some(),
        "the person's disabled schedule stays where they left it"
    );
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

#[tokio::test]
async fn the_next_wake_is_the_earliest_due_or_retry_time() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    let now = ts("2026-01-15T12:00:00Z")?;
    assert_eq!(
        schedule::next_wake_in(&context, now).await?,
        None,
        "nothing stored means nothing to wait for"
    );

    schedule::save_schedule(
        &context,
        one_shot("later", "2026-01-15T18:00:00Z", None),
        now,
    )
    .await?;
    schedule::save_schedule(
        &context,
        one_shot("sooner", "2026-01-15T13:00:00Z", None),
        now,
    )
    .await?;
    assert_eq!(
        schedule::next_wake_in(&context, now).await?,
        Some(std::time::Duration::from_secs(3600)),
        "the earliest due time wins"
    );

    // A claimed firing waiting on its retry is the next thing to look at.
    schedule::save_schedule(&context, cron("daily", "0 9 * * *", Some(3600)), now).await?;
    host.put(
        "schedule/daily",
        json!({
            "id": "daily",
            "title": "daily",
            "run_at": "0 9 * * *",
            "text": "x",
            "ttl_seconds": 3600,
            "enabled": true,
            "created_at": "2026-01-15T12:00:00Z",
            "is_one_shot": false,
            "next_run_at": "2026-01-16T09:00:00Z",
            "inflight": { "scheduled_at": "2026-01-15T11:00:00Z", "retry_at": "2026-01-15T12:05:00Z", "attempts": 1 }
        }),
    );
    assert_eq!(
        schedule::next_wake_in(&context, now).await?,
        Some(std::time::Duration::from_secs(300)),
        "a retry time in five minutes comes before the due times"
    );
    Ok(())
}
