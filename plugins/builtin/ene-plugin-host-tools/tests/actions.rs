//! The `schedule.v1` actions: list, save and delete, their typed errors, and
//! reading `run_at` in the host's IANA timezone.

mod common;

use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::{ActionRpcError, Extension};
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::Timestamp;
use serde_json::{Value, json};

use common::{initialized_plugin, one_shot, with_timezone};

fn ts(text: &str) -> anyhow::Result<Timestamp> {
    Ok(text.parse::<Timestamp>()?)
}

/// The typed error a failed action answers with.
fn action_error(error: &anyhow::Error) -> anyhow::Result<&ActionError> {
    error
        .downcast_ref::<ActionError>()
        .ok_or_else(|| anyhow::anyhow!("the failure is not a typed action error: {error}"))
}

/// The `dates` of the records the test seeded, in listed order.
fn ids(listed: &Value) -> Vec<String> {
    listed["entries"].as_array().map_or_default(|entries| {
        entries
            .iter()
            .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
            .collect()
    })
}

#[tokio::test]
async fn a_saved_schedule_is_settings_data_and_lists_and_deletes() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    assert_eq!(
        plugin
            .invoke_action("schedule.list".to_owned(), json!({}))
            .await
            .map_err(ActionRpcError::into_anyhow)?,
        json!({ "entries": [] })
    );

    let saved = plugin
        .invoke_action(
            "schedule.save".to_owned(),
            json!({ "title": "standup", "run_at": "2026-01-16T09:00:00Z",
                    "text": "It is standup time.", "ttl_seconds": 300, "enabled": true }),
        )
        .await
        .map_err(ActionRpcError::into_anyhow)?;
    assert_eq!(saved["title"], json!("standup"));
    assert_eq!(saved["run_at"], json!("2026-01-16T09:00:00Z"));
    let id = saved["id"].as_str().unwrap_or_default().to_owned();

    // Settings-class data is what keeps a schedule through a history erase, and
    // the next firing is computed on the way in.
    let key = format!("schedule/{id}");
    assert_eq!(host.class(&key), Some(DataClass::Settings));
    let stored = host.get(&key).unwrap_or_default();
    assert_eq!(stored["next_run_at"], json!("2026-01-16T09:00:00Z"));

    let listed = plugin
        .invoke_action("schedule.list".to_owned(), json!({}))
        .await
        .map_err(ActionRpcError::into_anyhow)?;
    assert_eq!(listed["entries"][0]["id"], json!(id));

    // Delete answers null, and deleting a missing schedule still succeeds.
    for _ in 0..2 {
        let deleted = plugin
            .invoke_action("schedule.delete".to_owned(), json!({ "id": id }))
            .await
            .map_err(ActionRpcError::into_anyhow)?;
        assert_eq!(deleted, Value::Null);
    }
    assert_eq!(
        plugin
            .invoke_action("schedule.list".to_owned(), json!({}))
            .await
            .map_err(ActionRpcError::into_anyhow)?,
        json!({ "entries": [] })
    );
    Ok(())
}

#[tokio::test]
async fn unusable_input_is_a_typed_error() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;

    for (params, field) in [
        (
            json!({ "title": "x", "run_at": "not a time", "text": "y", "enabled": true }),
            "run_at",
        ),
        (
            json!({ "title": "", "run_at": "2026-01-16T09:00:00Z", "text": "y", "enabled": true }),
            "title",
        ),
        (
            json!({ "title": "x", "run_at": "2026-01-16T09:00:00Z", "text": " ", "enabled": true }),
            "text",
        ),
    ] {
        let described = params.to_string();
        let error = plugin
            .invoke_action("schedule.save".to_owned(), params)
            .await
            .expect_err("an unusable save must fail")
            .into_anyhow();
        match action_error(&error)? {
            ActionError::InvalidInput { field: blamed, .. } => {
                assert_eq!(blamed.as_deref(), Some(field), "{described}")
            }
            other => return Err(anyhow::anyhow!("unexpected error for {described}: {other}")),
        }
    }

    let error = plugin
        .invoke_action("schedule.unknown".to_owned(), json!({}))
        .await
        .expect_err("an unknown action must fail")
        .into_anyhow();
    assert!(
        matches!(action_error(&error)?, ActionError::NotFound(_)),
        "{error}"
    );
    Ok(())
}

#[tokio::test]
async fn run_at_is_read_in_the_host_timezone() -> anyhow::Result<()> {
    // 2026-01-15T12:00:00Z is a Thursday. 09:00 in Asia/Tokyo is 00:00 UTC, and
    // the morning after the American switch to daylight time is an hour earlier
    // in UTC for the same wall clock.
    for (timezone, run_at, now, expected) in [
        (
            "UTC",
            "0 9 * * *",
            "2026-01-15T12:00:00Z",
            "2026-01-16T09:00:00Z",
        ),
        (
            "Asia/Tokyo",
            "0 9 * * *",
            "2026-01-15T12:00:00Z",
            "2026-01-16T00:00:00Z",
        ),
        (
            "UTC",
            "2026-01-16T09:00",
            "2026-01-15T12:00:00Z",
            "2026-01-16T09:00:00Z",
        ),
        (
            "Asia/Tokyo",
            "2026-01-16T09:00:00",
            "2026-01-15T12:00:00Z",
            "2026-01-16T00:00:00Z",
        ),
        (
            "America/New_York",
            "0 9 * * *",
            "2026-03-07T15:00:00Z",
            "2026-03-08T13:00:00Z",
        ),
    ] {
        let host = with_timezone(timezone);
        let schedule = one_shot("s1", run_at);
        let saved = schedule::save_schedule(&host.context(), schedule, ts(now)?).await?;
        assert_eq!(
            saved.next_run_at,
            Some(ts(expected)?),
            "{run_at} in {timezone}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_cron_that_never_fires_is_refused_and_never_stored() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    for run_at in ["0 0 30 2 *", "0 0 31 2 *"] {
        let error = schedule::save_schedule(
            &host.context(),
            one_shot("impossible", run_at),
            ts("2026-01-15T12:00:00Z")?,
        )
        .await
        .expect_err("an impossible date must be refused");
        match action_error(&error)? {
            ActionError::InvalidInput { field, message } => {
                assert_eq!(field.as_deref(), Some("run_at"));
                assert!(message.contains("never fires"), "{message}");
            }
            other => return Err(anyhow::anyhow!("unexpected error: {other}")),
        }
    }
    assert!(
        host.get("schedule/impossible").is_none(),
        "a schedule that never fires is never stored"
    );
    Ok(())
}

#[tokio::test]
async fn list_orders_by_the_instant_then_id_and_filters_by_companion() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    for (id, created_at, companion) in [
        ("b", "2026-01-02T00:00:00Z", "ene"),
        ("c", "2026-01-01T00:00:00Z", "other"),
        ("a", "2026-01-01T00:00:00Z", "ene"),
        ("half", "2026-01-01T00:00:00.5Z", "ene"),
        ("late", "2026-01-01T00:00:01Z", "ene"),
    ] {
        host.seed(
            &format!("schedule/{id}"),
            json!({ "id": id, "title": id, "run_at": "2026-01-16T09:00:00Z", "text": "x",
                    "enabled": true, "created_at": created_at, "companion_id": companion,
                    "next_run_at": "2026-01-16T09:00:00Z" }),
        );
    }

    let plugin = initialized_plugin(&host).await?;
    let all = plugin
        .invoke_action("schedule.list".to_owned(), json!({}))
        .await
        .map_err(ActionRpcError::into_anyhow)?;
    assert_eq!(
        ids(&all),
        ["a", "c", "half", "late", "b"],
        "a sub-second instant sorts after the plain one it is later than"
    );
    let mine = plugin
        .invoke_action("schedule.list".to_owned(), json!({ "companion_id": "ene" }))
        .await
        .map_err(ActionRpcError::into_anyhow)?;
    assert_eq!(ids(&mine), ["a", "half", "late", "b"]);
    Ok(())
}

#[tokio::test]
async fn saving_over_an_id_keeps_created_at_the_binding_and_the_flag() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let first = schedule::save_schedule(
        &host.context(),
        NewSchedule {
            companion_id: Some(CompanionId::from("ene")),
            proactive: true,
            ..one_shot("siesta", "2026-01-16T09:00:00Z")
        },
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    // The settings screen overwrites the same id, naming no companion.
    let plugin = initialized_plugin(&host).await?;
    let saved = plugin
        .invoke_action(
            "schedule.save".to_owned(),
            json!({ "id": "siesta", "title": "昼寝", "run_at": "0 14 * * *",
                    "text": "そろそろ休もう", "enabled": true }),
        )
        .await
        .map_err(ActionRpcError::into_anyhow)?;
    assert_eq!(saved["run_at"], json!("0 14 * * *"), "{saved}");
    assert_eq!(saved["created_at"], json!(first.entry.created_at));
    assert_eq!(
        saved["companion_id"],
        json!("ene"),
        "an absent companion_id keeps the stored binding: {saved}"
    );
    let stored = host.get("schedule/siesta").unwrap_or_default();
    assert_eq!(stored["proactive"], json!(true), "the flag survives");
    Ok(())
}
