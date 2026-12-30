//! The head-pinned `schedule` tool: it binds the calling companion from
//! `PluginToolCall` and scopes every action to that companion, it tells the
//! person's own schedules from the companion's, and it holds a self-schedule to
//! the guardrails of [tasks](docs/features/tasks.md).

mod common;

use ene_domain::id::CompanionId;
use ene_domain::types::ToolExposure;
use ene_plugin_abi::descriptor::HookEvent;
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::{Extension, HostPlugin, PluginToolCall};
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use common::{dyn_context, initialized_plugin, one_shot, with_timezone};

/// One tool call as the kernel sends it: `asked_by_person` says whether the turn
/// answers the person's own words.
fn call(arguments: Value, companion: Option<&str>, asked_by_person: bool) -> PluginToolCall {
    PluginToolCall {
        name: "schedule".to_owned(),
        arguments,
        scope: None,
        companion_id: companion.map(CompanionId::from),
        asked_by_person,
    }
}

fn extension_of(plugin: &HostToolsPlugin) -> anyhow::Result<&dyn Extension> {
    plugin
        .extension()
        .ok_or_else(|| anyhow::anyhow!("the plugin offers no extension"))
}

/// An ISO instant `seconds` from now.
fn in_seconds(seconds: i64) -> anyhow::Result<String> {
    Ok(Timestamp::now()
        .checked_add(SignedDuration::from_secs(seconds))?
        .to_string())
}

/// One `create` through the tool, as the model would send it.
async fn create(
    extension: &dyn Extension,
    run_at: &str,
    companion: &str,
    asked_by_person: bool,
) -> anyhow::Result<ToolCallOutput> {
    extension
        .call_tool(call(
            json!({ "action": "create", "title": "a reminder", "run_at": run_at, "text": "remember this" }),
            Some(companion),
            asked_by_person,
        ))
        .await
}

/// The id of a created entry.
fn id_of(output: &ToolCallOutput) -> anyhow::Result<String> {
    let entry: Value = serde_json::from_str(&output.text)?;
    entry["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("the created entry has no id: {}", output.text))
}

/// A schedule the person set, bound to `companion` (or host-wide).
async fn seed(
    host: &std::sync::Arc<common::FakeHost>,
    id: &str,
    companion: Option<&str>,
) -> anyhow::Result<()> {
    schedule::save_schedule(
        &dyn_context(host),
        NewSchedule {
            companion_id: companion.map(CompanionId::from),
            ..one_shot(id, "2026-01-16T09:00:00Z")
        },
        Timestamp::now(),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn the_tool_binds_lists_and_cancels_the_calling_companions_schedules() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let output = create(extension, &in_seconds(3600)?, "ene", true).await?;
    assert!(!output.is_error, "{}", output.text);
    let id = id_of(&output)?;
    let stored = host
        .get(&format!("schedule/{id}"))
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["companion_id"], json!("ene"), "bound to the caller");
    assert_eq!(
        stored["proactive"],
        json!(false),
        "the person asked for it, so it is not the companion's own"
    );

    // list sees only the calling companion's schedules.
    let own = extension
        .call_tool(call(json!({ "action": "list" }), Some("ene"), true))
        .await?;
    let listed: Value = serde_json::from_str(&own.text)?;
    assert_eq!(listed["entries"].as_array().map(Vec::len), Some(1));
    let other = extension
        .call_tool(call(json!({ "action": "list" }), Some("other"), true))
        .await?;
    let listed: Value = serde_json::from_str(&other.text)?;
    assert_eq!(listed["entries"], json!([]));

    // delete refuses another companion's schedule, then works for the owner.
    let refused = extension
        .call_tool(call(
            json!({ "action": "delete", "id": id }),
            Some("other"),
            true,
        ))
        .await?;
    assert!(refused.is_error, "another companion must not delete it");
    let deleted = extension
        .call_tool(call(
            json!({ "action": "delete", "id": id }),
            Some("ene"),
            true,
        ))
        .await?;
    assert!(!deleted.is_error, "{}", deleted.text);
    assert!(host.get(&format!("schedule/{id}")).is_none());

    let missing = extension
        .call_tool(call(
            json!({ "action": "delete", "id": id }),
            Some("ene"),
            true,
        ))
        .await?;
    assert!(missing.is_error, "deleting a missing schedule says so");
    Ok(())
}

#[tokio::test]
async fn a_call_without_a_companion_manages_nothing() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for asked_by_person in [true, false] {
        for arguments in [
            json!({ "action": "list" }),
            json!({ "action": "delete", "id": "anything" }),
        ] {
            let described = arguments.to_string();
            let output = extension
                .call_tool(call(arguments, None, asked_by_person))
                .await?;
            assert!(
                output.is_error,
                "a call with no companion is refused: {described}"
            );
        }
    }
    assert!(
        host.count("schedule/") == 0,
        "no host-wide schedule was created"
    );
    Ok(())
}

#[tokio::test]
async fn unusable_arguments_are_a_tool_error() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for arguments in [
        json!({ "action": "create", "title": "t", "run_at": "garbage", "text": "x" }),
        json!({ "action": "create", "title": "t", "text": "x" }),
        json!({ "action": "create", "run_at": in_seconds(60)?, "text": "x" }),
        json!({ "action": "delete" }),
        json!({ "action": "dance" }),
        json!({ "no_action": true }),
    ] {
        let described = arguments.to_string();
        let output = extension
            .call_tool(call(arguments, Some("ene"), true))
            .await?;
        assert!(output.is_error, "expected a tool error for {described}");
    }
    Ok(())
}

#[tokio::test]
async fn a_self_schedule_is_guardrailed() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // One-shot only, within 24 hours, with a window no longer than that horizon.
    // An older model's `proactive` flag changes nothing.
    for (run_at, ttl, blamed) in [
        ("0 9 * * *".to_owned(), None, "one-shot"),
        (in_seconds(25 * 3600)?, None, "24 hours"),
        (in_seconds(-60)?, None, "future"),
        (in_seconds(3600)?, Some(31_536_000), "24 hours"),
    ] {
        let output = extension
            .call_tool(call(
                json!({ "action": "create", "title": "mine", "run_at": run_at,
                        "text": "remember this", "ttl_seconds": ttl, "proactive": false }),
                Some("ene"),
                false,
            ))
            .await?;
        assert!(
            output.is_error,
            "a self-schedule of `{run_at}` must be refused: {}",
            output.text
        );
        assert!(
            output.text.contains(blamed),
            "the refusal of `{run_at}` says what to change: {}",
            output.text
        );
    }

    // Three within 24 hours pass and are the companion's own; the fourth is
    // refused, while another companion still has its own three.
    for hours in [1_i64, 2, 3] {
        let output = create(extension, &in_seconds(hours * 3600)?, "ene", false).await?;
        assert!(!output.is_error, "{hours}h ahead: {}", output.text);
        assert_eq!(
            host.get(&format!("schedule/{}", id_of(&output)?))
                .map(|stored| stored["proactive"].clone()),
            Some(json!(true))
        );
    }
    let output = create(extension, &in_seconds(4 * 3600)?, "ene", false).await?;
    assert!(output.is_error, "a fourth one: {}", output.text);
    assert!(output.text.contains('3'), "{}", output.text);
    let output = create(extension, &in_seconds(5 * 3600)?, "other", false).await?;
    assert!(!output.is_error, "another companion: {}", output.text);
    Ok(())
}

#[tokio::test]
async fn the_person_may_schedule_anything() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // A repeating schedule, two days out, and as many as the person likes.
    for run_at in [
        "0 9 * * *".to_owned(),
        in_seconds(48 * 3600)?,
        in_seconds(72 * 3600)?,
        in_seconds(120 * 3600)?,
    ] {
        let output = create(extension, &run_at, "ene", true).await?;
        assert!(
            !output.is_error,
            "the person's schedule of `{run_at}` must be accepted: {}",
            output.text
        );
        assert_eq!(
            host.get(&format!("schedule/{}", id_of(&output)?))
                .map(|stored| stored["proactive"].clone()),
            Some(json!(false))
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_self_made_turn_touches_only_its_own_self_schedules() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    seed(&host, "persons-own", Some("ene")).await?;
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;
    let kept = host.get("schedule/persons-own");

    // The companion's own turn may neither cancel what the person set nor write
    // over it by reusing its id.
    for arguments in [
        json!({ "action": "delete", "id": "persons-own" }),
        json!({ "action": "create", "id": "persons-own", "title": "mine now",
                "run_at": in_seconds(3600)?, "text": "replaced" }),
    ] {
        let described = arguments.to_string();
        let output = extension
            .call_tool(call(arguments, Some("ene"), false))
            .await?;
        assert!(
            output.is_error,
            "a self-made turn keeps the person's schedule: {described} / {}",
            output.text
        );
    }
    assert_eq!(host.get("schedule/persons-own"), kept);

    // Its own self-schedule it may cancel, and the person's turn may cancel
    // theirs.
    let own = create(extension, &in_seconds(3600)?, "ene", false).await?;
    let id = id_of(&own)?;
    for (arguments, companion, asked_by_person) in [
        (json!({ "action": "delete", "id": id }), "ene", false),
        (
            json!({ "action": "delete", "id": "persons-own" }),
            "ene",
            true,
        ),
    ] {
        let output = extension
            .call_tool(call(arguments, Some(companion), asked_by_person))
            .await?;
        assert!(!output.is_error, "{}", output.text);
    }
    assert_eq!(host.count("schedule/"), 0);
    Ok(())
}

#[tokio::test]
async fn a_schedule_that_is_not_the_callers_is_never_overwritten() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    seed(&host, "person-own", None).await?;
    seed(&host, "other-own", Some("other")).await?;
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for id in ["person-own", "other-own"] {
        let output = extension
            .call_tool(call(
                json!({ "action": "create", "id": id, "title": "hijacked",
                        "run_at": in_seconds(3600)?, "text": "taken over" }),
                Some("ene"),
                true,
            ))
            .await?;
        assert!(
            output.is_error,
            "`{id}` belongs to somebody else: {}",
            output.text
        );
        assert_eq!(
            host.get(&format!("schedule/{id}"))
                .map(|stored| stored["title"].clone()),
            Some(json!("standup")),
            "the record is untouched"
        );
    }

    // The companion may still replace its own.
    for title in ["mine", "mine again"] {
        let output = extension
            .call_tool(call(
                json!({ "action": "create", "id": "mine", "title": title,
                        "run_at": in_seconds(3600)?, "text": "kept" }),
                Some("ene"),
                false,
            ))
            .await?;
        assert!(!output.is_error, "{}", output.text);
    }
    assert_eq!(
        host.get("schedule/mine")
            .map(|stored| stored["title"].clone()),
        Some(json!("mine again"))
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_self_schedules_stop_at_three() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for hours in [1_i64, 2] {
        let output = create(extension, &in_seconds(hours * 3600)?, "ene", false).await?;
        assert!(!output.is_error, "{}", output.text);
    }

    // Two turns of the same companion save at the same instant: the count check
    // and the save cannot interleave, so only one of them finds room.
    let (third, fourth) = (in_seconds(3 * 3600)?, in_seconds(4 * 3600)?);
    let (first, second) = tokio::join!(
        create(extension, &third, "ene", false),
        create(extension, &fourth, "ene", false),
    );
    let (first, second) = (first?, second?);
    assert!(
        first.is_error != second.is_error,
        "exactly one of two concurrent self-schedules must be refused: {} / {}",
        first.text,
        second.text
    );
    assert_eq!(
        host.count("schedule/"),
        3,
        "two concurrent saves never exceed three"
    );
    Ok(())
}

#[tokio::test]
async fn the_descriptor_pins_the_tool_and_declares_the_deletion_hook() -> anyhow::Result<()> {
    let host = with_timezone("UTC");
    let descriptor = initialized_plugin(&host).await?.descriptor();

    let tool = descriptor
        .tools
        .iter()
        .find(|tool| tool.name == "schedule")
        .ok_or_else(|| anyhow::anyhow!("the schedule tool is not declared"))?;
    assert_eq!(
        tool.exposure,
        ToolExposure::HeadPinned,
        "the head keeps the schedule tool pinned without blocking the turn"
    );
    assert!(
        descriptor
            .hooks
            .iter()
            .any(|hook| hook.event == HookEvent::OnCompanionDeleted),
        "the host only calls the hooks a plugin declares"
    );
    Ok(())
}
