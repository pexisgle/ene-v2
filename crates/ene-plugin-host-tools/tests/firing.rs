//! The due pass: a one-shot is deleted once it fired, a cron moves on and
//! collapses missed occurrences, a firing past its delivery window is skipped, a
//! failed emit is retried by a later tick, and a schedule the person edited or
//! deleted while it fired keeps that change.

mod common;

use ene_domain::id::CompanionId;
use ene_domain::safety::{Stimulus, StimulusKind};
use ene_domain::types::Urgency;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::Timestamp;
use serde_json::{Value, json};

use common::{FakeHost, dyn_context, initialized_plugin, one_shot, with_timezone, with_ttl};

fn ts(text: &str) -> anyhow::Result<Timestamp> {
    Ok(text.parse::<Timestamp>()?)
}

/// The stored record of `id`; `None` when it is gone.
fn stored(host: &FakeHost, id: &str) -> Option<Value> {
    host.get(&format!("schedule/{id}"))
}

/// The next firing the stored record of `id` holds.
fn next_run_at(host: &FakeHost, id: &str) -> Option<Value> {
    stored(host, id).map(|stored| stored["next_run_at"].clone())
}

/// The stimulus emitted for the schedule `id`.
fn delivered<'a>(emitted: &'a [Stimulus], id: &str) -> anyhow::Result<&'a Stimulus> {
    emitted
        .iter()
        .find(|stimulus| stimulus.metadata.get("schedule_id") == Some(&json!(id)))
        .ok_or_else(|| anyhow::anyhow!("no stimulus for `{id}`"))
}

/// The ids of every stimulus emitted so far.
fn emitted_ids(host: &FakeHost) -> Vec<String> {
    host.emitted()
        .iter()
        .map(|stimulus| stimulus.id.clone())
        .collect()
}

#[tokio::test]
async fn a_one_shot_fires_once_and_is_deleted() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    schedule::save_schedule(
        &context,
        one_shot("s1", "2026-01-16T09:00:00Z"),
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    let early = ts("2026-01-16T08:59:59Z")?;
    assert_eq!(schedule::check_due_at(&context, early).await?, 0);
    assert!(host.emitted().is_empty(), "nothing was due yet");

    let fire_at = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 1);
    let stimulus = delivered(&host.emitted(), "s1")?.clone();
    assert_eq!(stimulus.id, format!("sched:s1:{fire_at}"));
    assert_eq!(stimulus.kind, StimulusKind::ScheduleDue);
    assert_eq!(stimulus.urgency, Urgency::Queue);
    assert_eq!(
        stimulus.target_companion_id,
        Some(CompanionId::from("ene")),
        "the stimulus reaches the companion its schedule names"
    );
    assert_eq!(stimulus.text.as_deref(), Some("It is standup time."));
    assert_eq!(
        stimulus.metadata.get("label"),
        Some(&json!("予定：standup"))
    );
    assert_eq!(
        stimulus.metadata.get("proactive"),
        None,
        "the person's schedule is not marked as the companion's own"
    );

    // A fired one-shot is deleted, and never fires again however late the pass.
    assert!(stored(&host, "s1").is_none(), "{:?}", host.keys());
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 0);
    let late = ts("2026-02-01T00:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, late).await?, 0);
    assert_eq!(host.emitted().len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_cron_moves_on_and_collapses_missed_occurrences() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    let daily = one_shot("daily", "0 9 * * *");
    schedule::save_schedule(&context, daily, ts("2026-01-15T12:00:00Z")?).await?;

    let first = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, first).await?, 1);
    assert_eq!(
        next_run_at(&host, "daily"),
        Some(json!("2026-01-17T09:00:00Z")),
        "a fired cron keeps its next occurrence"
    );
    assert_eq!(
        schedule::check_due_at(&context, first).await?,
        0,
        "the same occurrence never fires twice"
    );

    // The host was off for two mornings: one firing, for the latest 09:00.
    let back = ts("2026-01-19T12:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, back).await?, 1);
    let latest = ts("2026-01-19T09:00:00Z")?;
    assert_eq!(
        emitted_ids(&host),
        [
            format!("sched:daily:{first}"),
            format!("sched:daily:{latest}")
        ],
        "the two missed mornings are one firing"
    );
    assert_eq!(
        next_run_at(&host, "daily"),
        Some(json!("2026-01-20T09:00:00Z"))
    );
    Ok(())
}

#[tokio::test]
async fn a_firing_past_its_delivery_window_is_skipped() -> anyhow::Result<()> {
    // Two minutes late: a 60-second window has passed, an hour's has not.
    for (run_at, ttl, fired, after) in [
        ("2026-01-16T09:00:00Z", 60, 0, None),
        ("0 9 * * *", 60, 0, Some("2026-01-17T09:00:00Z")),
        ("2026-01-16T09:00:00Z", 3600, 1, None),
    ] {
        let host = with_timezone("UTC");
        let context = dyn_context(&host);
        let windowed = with_ttl(one_shot("ttl", run_at), ttl);
        schedule::save_schedule(&context, windowed, ts("2026-01-15T12:00:00Z")?).await?;

        let late = ts("2026-01-16T09:02:00Z")?;
        assert_eq!(
            schedule::check_due_at(&context, late).await?,
            fired,
            "{run_at} with a {ttl}-second window"
        );
        assert_eq!(
            next_run_at(&host, "ttl"),
            after.map(|at| json!(at)),
            "{run_at} with a {ttl}-second window"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_stimulus_carries_the_expiry_and_the_proactive_mark() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    let now = ts("2026-01-15T12:00:00Z")?;
    // The companion's own: a 24-hour window it never named, and the mark.
    let own = NewSchedule {
        proactive: true,
        ..one_shot("self", "2026-01-16T09:00:00Z")
    };
    schedule::save_schedule(&context, own, now).await?;
    // The person's own, with an explicit TTL and without one.
    let person = with_ttl(one_shot("person", "2026-01-16T09:00:00Z"), 600);
    schedule::save_schedule(&context, person, now).await?;
    schedule::save_schedule(&context, one_shot("open", "2026-01-16T09:00:00Z"), now).await?;

    let fire_at = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 3);
    let emitted = host.emitted();
    let own = delivered(&emitted, "self")?;
    assert_eq!(own.metadata.get("proactive"), Some(&json!(true)));
    assert_eq!(
        own.expires_at.as_deref(),
        Some("2026-01-17T09:00:00Z"),
        "a proactive firing expires after its default 24 hours"
    );
    assert_eq!(
        delivered(&emitted, "person")?.expires_at.as_deref(),
        Some("2026-01-16T09:10:00Z")
    );
    assert_eq!(
        delivered(&emitted, "open")?.expires_at,
        None,
        "a schedule the person left without a window has none"
    );
    Ok(())
}

#[tokio::test]
async fn a_change_made_while_it_fires_wins() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    let now = ts("2026-01-15T12:00:00Z")?;
    for id in ["edited", "gone"] {
        schedule::save_schedule(&context, one_shot(id, "2026-01-16T09:00:00Z"), now).await?;
    }

    // At the instant they fire, the person moves one later and deletes the
    // other. Their writes land before the record is moved on.
    let person = host.clone();
    host.on_emit(move |stimulus| {
        match stimulus.metadata.get("schedule_id") {
            Some(id) if id == &json!("edited") => person.seed(
                "schedule/edited",
                json!({ "id": "edited", "title": "moved", "run_at": "2026-01-16T18:00:00Z",
                        "text": "the edited words", "enabled": true,
                        "created_at": "2026-01-15T12:00:00Z", "companion_id": "ene",
                        "next_run_at": "2026-01-16T18:00:00Z" }),
            ),
            Some(id) if id == &json!("gone") => person.remove("schedule/gone"),
            _ => {}
        }
        Ok(())
    });

    let fire_at = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 2);
    let kept = stored(&host, "edited").ok_or_else(|| anyhow::anyhow!("the edit is gone"))?;
    assert_eq!(kept["title"], json!("moved"), "the edit is not undone");
    assert_eq!(kept["next_run_at"], json!("2026-01-16T18:00:00Z"));
    assert!(
        stored(&host, "gone").is_none(),
        "a schedule deleted during its firing never comes back"
    );

    // The edited schedule fires at the time the person chose.
    let before = ts("2026-01-16T17:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, before).await?, 0);
    let after = ts("2026-01-16T18:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, after).await?, 1);
    assert_eq!(host.emitted()[2].text.as_deref(), Some("the edited words"));
    Ok(())
}

#[tokio::test]
async fn a_failed_emit_is_delivered_by_a_later_tick_exactly_once() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    let retried = with_ttl(one_shot("retried", "2026-01-16T09:00:00Z"), 3600);
    schedule::save_schedule(&context, retried, ts("2026-01-15T12:00:00Z")?).await?;
    host.refuse_emit("no such companion: ene");

    let fire_at = ts("2026-01-16T09:00:00Z")?;
    for _ in 0..3 {
        assert_eq!(
            schedule::check_due_at(&context, fire_at).await?,
            0,
            "a refused emit delivers nothing"
        );
        assert_eq!(
            next_run_at(&host, "retried"),
            Some(json!("2026-01-16T09:00:00Z")),
            "the record waits for its firing"
        );
    }
    assert!(host.emitted().is_empty(), "nothing was recorded");

    // The tick after the host recovered delivers it once, under the id of the
    // occurrence it belongs to.
    host.accept_emit();
    let later = ts("2026-01-16T09:30:00Z")?;
    assert_eq!(schedule::check_due_at(&context, later).await?, 1);
    assert_eq!(
        emitted_ids(&host),
        [format!("sched:retried:{fire_at}")],
        "the retried firing keeps the id of its occurrence"
    );
    assert!(stored(&host, "retried").is_none(), "it is gone for good");
    let after = ts("2026-01-16T09:31:00Z")?;
    assert_eq!(schedule::check_due_at(&context, after).await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_failing_schedule_does_not_stop_the_others() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    let now = ts("2026-01-15T12:00:00Z")?;
    for id in ["refused", "delivered"] {
        schedule::save_schedule(&context, one_shot(id, "2026-01-16T09:00:00Z"), now).await?;
    }
    host.on_emit(|stimulus| match stimulus.metadata.get("schedule_id") {
        Some(id) if id == &json!("refused") => Err(anyhow::anyhow!("no such companion: ene")),
        _ => Ok(()),
    });

    let fire_at = ts("2026-01-16T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, fire_at).await?, 1);
    let delivered: Vec<String> = host
        .emitted()
        .iter()
        .filter_map(|stimulus| {
            stimulus
                .metadata
                .get("schedule_id")?
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(delivered, ["delivered"]);
    assert!(
        stored(&host, "refused").is_some(),
        "the refused schedule waits for the next tick"
    );
    Ok(())
}

#[tokio::test]
async fn a_disabled_schedule_never_fires() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let context = dyn_context(&host);
    let off = NewSchedule {
        enabled: false,
        ..one_shot("off-1", "2026-01-16T09:00:00Z")
    };
    schedule::save_schedule(&context, off, ts("2026-01-15T12:00:00Z")?).await?;

    let later = ts("2026-01-17T09:00:00Z")?;
    assert_eq!(schedule::check_due_at(&context, later).await?, 0);
    assert!(
        stored(&host, "off-1").is_some(),
        "the person's disabled schedule stays where they left it"
    );
    Ok(())
}

#[tokio::test]
async fn a_restart_fires_what_came_due_while_the_host_was_off() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    // A record the previous version of the plugin wrote: string times and the
    // in-flight fields it used to keep.
    host.seed(
        "schedule/offline",
        json!({ "id": "offline", "title": "while away", "run_at": "2026-01-16T09:00:00Z",
                "text": "deliver me once", "enabled": true,
                "created_at": "2026-01-15T12:00:00Z", "companion_id": "ene",
                "is_one_shot": true, "proactive": true,
                "next_run_at": "2026-01-16T09:00:00Z", "last_fired_at": null,
                "inflight": { "scheduled_at": "2026-01-16T08:00:00Z", "attempts": 1 } }),
    );

    let plugin = initialized_plugin(&host).await?;
    assert_eq!(plugin.check_due_at(ts("2026-01-16T11:00:00Z")?).await?, 1);
    assert_eq!(
        emitted_ids(&host),
        ["sched:offline:2026-01-16T09:00:00Z".to_owned()]
    );
    assert_eq!(host.emitted()[0].text.as_deref(), Some("deliver me once"));
    assert!(stored(&host, "offline").is_none());

    // A second start finds nothing left to deliver.
    let plugin = initialized_plugin(&host).await?;
    assert_eq!(plugin.check_due_at(ts("2026-01-16T12:00:00Z")?).await?, 0);
    assert_eq!(host.emitted().len(), 1);
    Ok(())
}
