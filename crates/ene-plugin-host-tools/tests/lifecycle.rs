//! A deleted companion: every schedule bound to it goes, including one whose
//! firing was already claimed, so nothing is ever delivered to a companion that
//! no longer exists.

mod common;

use ene_domain::id::CompanionId;
use ene_plugin_abi::descriptor::HookEvent;
use ene_plugin_abi::hooks::OnCompanionDeletedInput;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::Timestamp;
use serde_json::json;

use common::MockHost;

fn bound(id: &str, companion: Option<&str>) -> NewSchedule {
    NewSchedule {
        id: Some(id.to_owned()),
        title: id.to_owned(),
        run_at: "2026-01-16T09:00:00Z".to_owned(),
        text: "kept".to_owned(),
        ttl_seconds: None,
        enabled: true,
        companion_id: companion.map(CompanionId::from),
        proactive: false,
    }
}

/// Runs the `on_companion_deleted` hook the host sends.
async fn deleted(plugin: &HostToolsPlugin, companion: &str) -> anyhow::Result<()> {
    let extension = plugin
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))?;
    extension
        .on_companion_deleted(OnCompanionDeletedInput {
            companion_id: CompanionId::from(companion),
        })
        .await
}

#[tokio::test]
async fn a_deleted_companion_leaves_no_schedules_behind() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    let now: Timestamp = "2026-01-15T12:00:00Z".parse()?;
    for (id, companion) in [
        ("gone-1", Some("ene")),
        ("gone-2", Some("ene")),
        ("other-1", Some("other")),
        ("shared", None),
    ] {
        schedule::save_schedule(&context, bound(id, companion), now).await?;
    }
    // A firing the ticker had already claimed when the companion was deleted.
    host.put(
        "schedule/gone-2",
        json!({
            "id": "gone-2",
            "title": "gone-2",
            "run_at": "2026-01-16T09:00:00Z",
            "text": "kept",
            "enabled": true,
            "created_at": "2026-01-15T12:00:00Z",
            "companion_id": "ene",
            "is_one_shot": true,
            "next_run_at": null,
            "inflight": { "scheduled_at": "2026-01-16T09:00:00Z", "attempts": 0 }
        }),
    );

    let plugin = common::initialized_plugin(&host).await?;
    deleted(&plugin, "ene").await?;

    assert!(
        host.stored("schedule/gone-1").is_none(),
        "nothing of the deleted companion is left: {:?}",
        host.keys()
    );
    assert!(
        host.stored("schedule/gone-2").is_none(),
        "the claimed firing goes with the companion"
    );
    assert!(
        host.stored("schedule/other-1").is_some(),
        "another companion keeps its own"
    );
    assert!(
        host.stored("schedule/shared").is_some(),
        "a host-wide schedule is not one companion's"
    );

    // Nothing fires for the deleted companion either: only the schedules that
    // outlived it deliver.
    assert_eq!(
        schedule::check_due_at(&context, "2026-01-16T09:00:00Z".parse()?).await?,
        2
    );
    let delivered: Vec<String> = host
        .emitted()
        .iter()
        .filter_map(|stimulus| stimulus.metadata.get("schedule_id"))
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        delivered,
        ["other-1", "shared"],
        "a deleted companion is never asked again"
    );
    Ok(())
}

#[tokio::test]
async fn the_descriptor_declares_the_deletion_hook() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = common::initialized_plugin(&host).await?;
    assert!(
        plugin
            .descriptor()
            .hooks
            .iter()
            .any(|hook| hook.event == HookEvent::OnCompanionDeleted),
        "the host only calls the hooks a plugin declares"
    );
    Ok(())
}
