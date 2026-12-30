//! The `schedule.v1` standard actions: list, save (one-shot and cron),
//! delete, validation errors and the host-timezone next-occurrence computation.

mod common;

use std::sync::Arc;

use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::{Extension, HostContext, HostPlugin};
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::Timestamp;
use serde_json::{Value, json};

use common::{MockHost, initialized_plugin};

fn ts(text: &str) -> anyhow::Result<Timestamp> {
    Ok(text.parse::<Timestamp>()?)
}

fn new_schedule(id: &str, run_at: &str) -> NewSchedule {
    NewSchedule {
        id: Some(id.to_owned()),
        title: "standup".to_owned(),
        run_at: run_at.to_owned(),
        text: "It is standup time.".to_owned(),
        ttl_seconds: None,
        enabled: true,
        companion_id: None,
        proactive: false,
    }
}

fn extension_of(plugin: &HostToolsPlugin) -> anyhow::Result<&dyn Extension> {
    plugin
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))
}

#[tokio::test]
async fn list_save_and_delete_a_one_shot_schedule() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let listed = extension.invoke_action("schedule.list", json!({})).await?;
    assert_eq!(listed, json!({ "entries": [] }));

    let saved = extension
        .invoke_action(
            "schedule.save",
            json!({
                "title": "standup",
                "run_at": "2026-01-16T09:00:00Z",
                "text": "It is standup time.",
                "ttl_seconds": 300,
                "enabled": true
            }),
        )
        .await?;
    let id = saved["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the saved entry has no id"))?
        .to_owned();
    assert_eq!(saved["title"], json!("standup"));
    assert_eq!(saved["run_at"], json!("2026-01-16T09:00:00Z"));

    // Stored as settings-class data under schedule/{id}, next firing computed.
    let key = format!("schedule/{id}");
    let stored = host
        .stored(&key)
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(host.data_class(&key), Some(DataClass::Settings));
    assert_eq!(stored["next_run_at"], json!("2026-01-16T09:00:00Z"));
    assert_eq!(stored["is_one_shot"], json!(true));
    assert_eq!(stored["proactive"], json!(false));
    assert_eq!(stored["companion_id"], Value::Null);

    let listed = extension.invoke_action("schedule.list", json!({})).await?;
    assert_eq!(listed["entries"].as_array().map(Vec::len), Some(1));
    assert_eq!(listed["entries"][0]["id"], json!(id));

    // Delete answers null and is idempotent.
    assert_eq!(
        extension
            .invoke_action("schedule.delete", json!({ "id": id }))
            .await?,
        Value::Null
    );
    assert_eq!(
        extension
            .invoke_action("schedule.delete", json!({ "id": id }))
            .await?,
        Value::Null,
        "deleting a missing schedule still succeeds"
    );
    let listed = extension.invoke_action("schedule.list", json!({})).await?;
    assert_eq!(listed["entries"], json!([]));
    Ok(())
}

#[tokio::test]
async fn an_invalid_run_at_is_a_typed_action_error() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let error = extension
        .invoke_action(
            "schedule.save",
            json!({ "title": "x", "run_at": "not a time", "text": "y", "enabled": true }),
        )
        .await
        .expect_err("an invalid run_at must fail");
    match error.downcast_ref::<ActionError>() {
        Some(ActionError::InvalidInput { field, message }) => {
            assert_eq!(field.as_deref(), Some("run_at"));
            assert!(message.contains("not a time"), "{message}");
        }
        other => return Err(anyhow::anyhow!("unexpected error: {other:?}")),
    }

    for (params, field) in [
        (
            json!({ "title": "", "run_at": "2026-01-16T09:00:00Z", "text": "y", "enabled": true }),
            "title",
        ),
        (
            json!({ "title": "x", "run_at": "2026-01-16T09:00:00Z", "text": " ", "enabled": true }),
            "text",
        ),
    ] {
        let error = extension
            .invoke_action("schedule.save", params)
            .await
            .expect_err("an empty field must fail");
        match error.downcast_ref::<ActionError>() {
            Some(ActionError::InvalidInput { field: blamed, .. }) => {
                assert_eq!(blamed.as_deref(), Some(field));
            }
            other => return Err(anyhow::anyhow!("unexpected error: {other:?}")),
        }
    }

    let error = extension
        .invoke_action("schedule.unknown", json!({}))
        .await
        .expect_err("an unknown action must fail");
    assert!(
        matches!(
            error.downcast_ref::<ActionError>(),
            Some(ActionError::NotFound(_))
        ),
        "{error}"
    );
    Ok(())
}

#[tokio::test]
async fn a_cron_schedule_computes_its_next_occurrence_in_the_host_timezone() -> anyhow::Result<()> {
    // 2026-01-15T12:00:00Z is a Thursday; "0 9 * * *" fires daily at 09:00.
    let now = ts("2026-01-15T12:00:00Z")?;

    let utc = MockHost::with_timezone("UTC");
    let saved =
        schedule::save_schedule(&utc.context(), new_schedule("cron-utc", "0 9 * * *"), now).await?;
    assert!(!saved.is_one_shot);
    assert_eq!(saved.next_run_at.as_deref(), Some("2026-01-16T09:00:00Z"));

    // The same wall clock in Asia/Tokyo is nine hours earlier in UTC.
    let tokyo = MockHost::with_timezone("Asia/Tokyo");
    let saved = schedule::save_schedule(
        &tokyo.context(),
        new_schedule("cron-tokyo", "0 9 * * *"),
        now,
    )
    .await?;
    assert_eq!(saved.next_run_at.as_deref(), Some("2026-01-16T00:00:00Z"));
    Ok(())
}

#[tokio::test]
async fn a_local_datetime_is_interpreted_in_the_host_timezone() -> anyhow::Result<()> {
    let now = ts("2026-01-15T12:00:00Z")?;

    let utc = MockHost::with_timezone("UTC");
    let saved = schedule::save_schedule(
        &utc.context(),
        new_schedule("local-utc", "2026-01-16T09:00"),
        now,
    )
    .await?;
    assert!(saved.is_one_shot);
    assert_eq!(saved.next_run_at.as_deref(), Some("2026-01-16T09:00:00Z"));

    let tokyo = MockHost::with_timezone("Asia/Tokyo");
    let saved = schedule::save_schedule(
        &tokyo.context(),
        new_schedule("local-tokyo", "2026-01-16T09:00:00"),
        now,
    )
    .await?;
    assert_eq!(saved.next_run_at.as_deref(), Some("2026-01-16T00:00:00Z"));
    Ok(())
}

#[tokio::test]
async fn a_cron_without_an_upcoming_occurrence_is_rejected() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    // February 30 never comes, and a wall clock a timezone skips never fires
    // either: both are refused while saving, not stored.
    for run_at in ["0 0 30 2 *", "0 0 31 2 *"] {
        let error = schedule::save_schedule(
            &host.context(),
            new_schedule("impossible", run_at),
            ts("2026-01-15T12:00:00Z")?,
        )
        .await
        .expect_err("an impossible date must be refused");
        match error.downcast_ref::<ActionError>() {
            Some(ActionError::InvalidInput { field, message }) => {
                assert_eq!(field.as_deref(), Some("run_at"));
                assert!(
                    message.contains("never fires"),
                    "the message says why: {message}"
                );
            }
            other => return Err(anyhow::anyhow!("unexpected error: {other:?}")),
        }
    }
    assert!(
        host.stored("schedule/impossible").is_none(),
        "a schedule that never fires is never stored"
    );
    Ok(())
}

#[tokio::test]
async fn list_sorts_by_created_at_then_id() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    for (id, created_at) in [
        ("b", "2026-01-02T00:00:00Z"),
        ("c", "2026-01-01T00:00:00Z"),
        ("a", "2026-01-01T00:00:00Z"),
    ] {
        let record = json!({
            "id": id,
            "title": id,
            "run_at": "2026-01-16T09:00:00Z",
            "text": "x",
            "enabled": true,
            "created_at": created_at,
            "is_one_shot": true,
            "next_run_at": "2026-01-16T09:00:00Z"
        });
        host.storage_set(&format!("schedule/{id}"), record, DataClass::Settings)
            .await?;
    }

    let plugin = initialized_plugin(&host).await?;
    let listed = extension_of(&plugin)?
        .invoke_action("schedule.list", json!({}))
        .await?;
    let ids: Vec<String> = listed["entries"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("entries is not an array"))?
        .iter()
        .map(|entry| {
            entry["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("an entry has no id"))
        })
        .collect::<anyhow::Result<_>>()?;
    assert_eq!(ids, ["a", "c", "b"]);
    Ok(())
}

#[tokio::test]
async fn saving_over_an_id_preserves_created_at_and_the_companion_binding() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context: Arc<dyn HostContext> = host.context();
    let first = schedule::save_schedule(
        &context,
        NewSchedule {
            companion_id: Some(CompanionId::from("ene")),
            proactive: true,
            ..new_schedule("s1", "2026-01-16T09:00:00Z")
        },
        ts("2026-01-15T12:00:00Z")?,
    )
    .await?;

    // The settings screen overwrites the same id through schedule.save.
    let plugin = initialized_plugin(&host).await?;
    let saved = extension_of(&plugin)?
        .invoke_action(
            "schedule.save",
            json!({
                "id": "s1",
                "title": "renamed",
                "run_at": "2026-01-17T09:00:00Z",
                "text": "new text",
                "enabled": true
            }),
        )
        .await?;
    assert_eq!(saved["title"], json!("renamed"));
    assert_eq!(saved["created_at"], json!(first.entry.created_at));

    let stored = host
        .stored("schedule/s1")
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["companion_id"], json!("ene"), "the binding survives");
    assert_eq!(stored["proactive"], json!(true), "the flag survives");
    assert_eq!(stored["next_run_at"], json!("2026-01-17T09:00:00Z"));
    Ok(())
}

#[tokio::test]
async fn list_can_filter_to_one_companion() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    let now = ts("2026-01-15T12:00:00Z")?;
    schedule::save_schedule(
        &context,
        NewSchedule {
            companion_id: Some(CompanionId::from("ene")),
            ..new_schedule("mine", "2026-01-16T09:00:00Z")
        },
        now,
    )
    .await?;
    schedule::save_schedule(
        &context,
        new_schedule("shared", "2026-01-16T10:00:00Z"),
        now,
    )
    .await?;

    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;
    let all = extension.invoke_action("schedule.list", json!({})).await?;
    assert_eq!(all["entries"].as_array().map(Vec::len), Some(2));
    let mine = extension
        .invoke_action("schedule.list", json!({ "companion_id": "ene" }))
        .await?;
    assert_eq!(mine["entries"].as_array().map(Vec::len), Some(1));
    assert_eq!(mine["entries"][0]["id"], json!("mine"));
    Ok(())
}

#[tokio::test]
async fn list_sorts_by_the_instant_created_at_names() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    for (id, created_at) in [
        ("half", "2026-01-01T00:00:00.5Z"),
        ("whole", "2026-01-01T00:00:00Z"),
        ("late", "2026-01-01T00:00:01Z"),
    ] {
        let record = json!({
            "id": id,
            "title": id,
            "run_at": "2026-01-16T09:00:00Z",
            "text": "x",
            "enabled": true,
            "created_at": created_at,
            "is_one_shot": true,
            "next_run_at": "2026-01-16T09:00:00Z"
        });
        host.storage_set(&format!("schedule/{id}"), record, DataClass::Settings)
            .await?;
    }

    let plugin = initialized_plugin(&host).await?;
    let listed = extension_of(&plugin)?
        .invoke_action("schedule.list", json!({}))
        .await?;
    let ids: Vec<String> = listed["entries"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("entries is not an array"))?
        .iter()
        .map(|entry| {
            entry["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("an entry has no id"))
        })
        .collect::<anyhow::Result<_>>()?;
    assert_eq!(
        ids,
        ["whole", "half", "late"],
        "a sub-second instant sorts after the plain one it is later than"
    );
    Ok(())
}

#[tokio::test]
async fn saving_a_schedule_binds_the_companion_the_settings_screen_names() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let saved = extension
        .invoke_action(
            "schedule.save",
            json!({
                "id": "siesta",
                "title": "昼寝",
                "run_at": "0 14 * * *",
                "text": "そろそろ休もう",
                "enabled": true,
                "companion_id": "ene"
            }),
        )
        .await?;
    assert_eq!(saved["companion_id"], json!("ene"), "{saved}");
    assert_eq!(
        saved["run_at"],
        json!("0 14 * * *"),
        "a repeating cron is the person's to set"
    );

    // A later save that names nobody keeps the binding the record holds.
    let resaved = extension
        .invoke_action(
            "schedule.save",
            json!({
                "id": "siesta",
                "title": "昼寝",
                "run_at": "0 15 * * *",
                "text": "そろそろ休もう",
                "enabled": true
            }),
        )
        .await?;
    assert_eq!(
        resaved["companion_id"],
        json!("ene"),
        "an absent companion_id keeps the stored binding: {resaved}"
    );
    Ok(())
}
