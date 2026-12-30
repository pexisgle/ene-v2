//! The head-pinned `schedule` tool: it binds the calling companion from
//! `PluginToolCall`, scopes list, create and delete to that companion, and
//! holds every schedule it creates to the proactive self-schedule
//! guardrails — the tool has no way to opt out of them.

mod common;

use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusKind;
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::{Extension, HostPlugin, PluginToolCall};
use ene_plugin_host_tools::HostToolsPlugin;
use ene_plugin_host_tools::schedule::{self, NewSchedule};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use common::{MockHost, initialized_plugin};

fn call(arguments: Value, companion: Option<&str>) -> PluginToolCall {
    PluginToolCall {
        asked_by_person: true,
        name: "schedule".to_owned(),
        arguments,
        scope: None,
        companion_id: companion.map(CompanionId::from),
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
    run_at: String,
    companion: &str,
) -> anyhow::Result<ToolCallOutput> {
    extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "self reminder",
                "run_at": run_at,
                "text": "remember this"
            }),
            Some(companion),
        ))
        .await
}

#[tokio::test]
async fn the_tool_binds_and_scopes_to_the_calling_companion() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "check the oven",
                "run_at": in_seconds(3600)?,
                "text": "The oven should be done."
            }),
            Some("ene"),
        ))
        .await?;
    assert!(!output.is_error, "{}", output.text);
    let entry: Value = serde_json::from_str(&output.text)?;
    let id = entry["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the created entry has no id"))?
        .to_owned();

    let stored = host
        .stored(&format!("schedule/{id}"))
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["companion_id"], json!("ene"), "bound to the caller");
    assert_eq!(
        stored["proactive"],
        json!(true),
        "every schedule the tool creates is the companion's own"
    );

    // list sees only the calling companion's schedules.
    let own = extension
        .call_tool(call(json!({ "action": "list" }), Some("ene")))
        .await?;
    assert!(!own.is_error, "{}", own.text);
    let listed: Value = serde_json::from_str(&own.text)?;
    assert_eq!(listed["entries"].as_array().map(Vec::len), Some(1));

    let other = extension
        .call_tool(call(json!({ "action": "list" }), Some("other")))
        .await?;
    let listed: Value = serde_json::from_str(&other.text)?;
    assert_eq!(listed["entries"], json!([]));

    // delete refuses another companion's schedule, then works for the owner.
    let refused = extension
        .call_tool(call(json!({ "action": "delete", "id": id }), Some("other")))
        .await?;
    assert!(refused.is_error, "another companion must not delete it");
    assert!(host.stored(&format!("schedule/{id}")).is_some());

    let deleted = extension
        .call_tool(call(json!({ "action": "delete", "id": id }), Some("ene")))
        .await?;
    assert!(!deleted.is_error, "{}", deleted.text);
    assert!(host.stored(&format!("schedule/{id}")).is_none());

    let missing = extension
        .call_tool(call(json!({ "action": "delete", "id": id }), Some("ene")))
        .await?;
    assert!(missing.is_error, "deleting a missing schedule says so");
    Ok(())
}

#[tokio::test]
async fn a_call_without_a_companion_manages_nothing() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for arguments in [
        json!({ "action": "list" }),
        json!({
            "action": "create",
            "title": "host wide",
            "run_at": in_seconds(600)?,
            "text": "nobody owns this"
        }),
        json!({ "action": "delete", "id": "anything" }),
    ] {
        let described = arguments.to_string();
        let output = extension.call_tool(call(arguments, None)).await?;
        assert!(
            output.is_error,
            "a call with no companion is refused: {described}"
        );
    }
    assert!(
        host.stored("schedule/anything").is_none(),
        "no host-wide schedule was created"
    );
    Ok(())
}

#[tokio::test]
async fn the_tool_reports_bad_input_as_a_tool_error() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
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
        let output = extension.call_tool(call(arguments, Some("ene"))).await?;
        assert!(output.is_error, "expected a tool error for {described}");
    }
    Ok(())
}

#[tokio::test]
async fn every_schedule_the_tool_creates_is_guardrailed() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // A repeating cron is refused: the tool only makes one-shot schedules.
    let output = create(extension, "0 9 * * *".to_owned(), "ene").await?;
    assert!(output.is_error, "a cron must be refused: {}", output.text);

    // Beyond 24 hours is refused.
    let output = create(extension, in_seconds(25 * 3600)?, "ene").await?;
    assert!(
        output.is_error,
        "a schedule beyond 24h must be refused: {}",
        output.text
    );

    // In the past is refused.
    let output = create(extension, in_seconds(-60)?, "ene").await?;
    assert!(
        output.is_error,
        "a schedule in the past must be refused: {}",
        output.text
    );

    // Three within 24 hours pass; the fourth active one is refused.
    for hours in [1_i64, 2, 3] {
        let output = create(extension, in_seconds(hours * 3600)?, "ene").await?;
        assert!(
            !output.is_error,
            "{hours}h ahead should pass: {}",
            output.text
        );
    }
    let output = create(extension, in_seconds(4 * 3600)?, "ene").await?;
    assert!(
        output.is_error,
        "a fourth active schedule must be refused: {}",
        output.text
    );

    // The limit is per companion: another companion still may.
    let output = create(extension, in_seconds(5 * 3600)?, "other").await?;
    assert!(
        !output.is_error,
        "another companion has its own three: {}",
        output.text
    );
    Ok(())
}

#[tokio::test]
async fn a_proactive_flag_the_model_still_sends_is_ignored() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // The old opt-out is no longer part of the schema, and passing it changes
    // nothing: the guardrails still apply.
    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "repeating",
                "run_at": "0 9 * * *",
                "text": "every morning",
                "proactive": false
            }),
            Some("ene"),
        ))
        .await?;
    assert!(
        output.is_error,
        "a cron is refused however the call is flagged: {}",
        output.text
    );

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "far away",
                "run_at": in_seconds(48 * 3600)?,
                "text": "two days out",
                "proactive": false
            }),
            Some("ene"),
        ))
        .await?;
    assert!(
        output.is_error,
        "beyond 24h is refused however the call is flagged: {}",
        output.text
    );

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "soon",
                "run_at": in_seconds(3600)?,
                "text": "within the hour"
            }),
            Some("ene"),
        ))
        .await?;
    assert!(!output.is_error, "{}", output.text);
    let entry: Value = serde_json::from_str(&output.text)?;
    let id = entry["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the created entry has no id"))?;
    let stored = host
        .stored(&format!("schedule/{id}"))
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["proactive"], json!(true));
    assert_eq!(stored["is_one_shot"], json!(true));
    Ok(())
}

#[tokio::test]
async fn the_tool_never_overwrites_a_schedule_it_does_not_own() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    let now = Timestamp::now();

    // The person's own schedule, and another companion's.
    for (id, companion) in [("person-own", None), ("other-own", Some("other"))] {
        schedule::save_schedule(
            &context,
            NewSchedule {
                id: Some(id.to_owned()),
                title: "mine".to_owned(),
                run_at: "2026-01-16T09:00:00Z".to_owned(),
                text: "kept".to_owned(),
                ttl_seconds: None,
                enabled: true,
                companion_id: companion.map(CompanionId::from),
                proactive: false,
            },
            now,
        )
        .await?;
    }

    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for id in ["person-own", "other-own"] {
        let output = extension
            .call_tool(call(
                json!({
                    "action": "create",
                    "id": id,
                    "title": "hijacked",
                    "run_at": in_seconds(3600)?,
                    "text": "taken over"
                }),
                Some("ene"),
            ))
            .await?;
        assert!(
            output.is_error,
            "`{id}` belongs to somebody else: {}",
            output.text
        );

        let stored = host
            .stored(&format!("schedule/{id}"))
            .ok_or_else(|| anyhow::anyhow!("the schedule disappeared"))?;
        assert_eq!(stored["title"], json!("mine"), "the record is untouched");
        assert_eq!(stored["text"], json!("kept"));
    }

    // The companion may still replace its own.
    let first = extension
        .call_tool(call(
            json!({
                "action": "create",
                "id": "mine",
                "title": "mine",
                "run_at": in_seconds(3600)?,
                "text": "first"
            }),
            Some("ene"),
        ))
        .await?;
    assert!(!first.is_error, "{}", first.text);
    let second = extension
        .call_tool(call(
            json!({
                "action": "create",
                "id": "mine",
                "title": "mine again",
                "run_at": in_seconds(7200)?,
                "text": "second"
            }),
            Some("ene"),
        ))
        .await?;
    assert!(
        !second.is_error,
        "its own schedule is replaceable: {}",
        second.text
    );
    let stored = host
        .stored("schedule/mine")
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["title"], json!("mine again"));
    Ok(())
}

#[tokio::test]
async fn a_schedule_the_tool_creates_fires_for_its_companion() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "self reminder",
                "run_at": in_seconds(3600)?,
                "text": "remember this"
            }),
            Some("ene"),
        ))
        .await?;
    assert!(!output.is_error, "{}", output.text);
    let entry: Value = serde_json::from_str(&output.text)?;
    let id = entry["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("the created entry has no id"))?;

    let stored = host
        .stored(&format!("schedule/{id}"))
        .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
    assert_eq!(stored["proactive"], json!(true));
    assert_eq!(stored["is_one_shot"], json!(true));
    assert_eq!(stored["companion_id"], json!("ene"));

    // The firing it holds is delivered to the companion that made it.
    let due = Timestamp::now().checked_add(SignedDuration::from_secs(3_600))?;
    assert_eq!(plugin.check_due_at(due).await?, 1, "one schedule fired");
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].kind, StimulusKind::ScheduleDue);
    assert_eq!(
        emitted[0].target_companion_id,
        Some(CompanionId::from("ene")),
        "the stimulus reaches the companion that scheduled it"
    );
    assert_eq!(emitted[0].text.as_deref(), Some("remember this"));
    Ok(())
}

#[tokio::test]
async fn a_delivery_window_beyond_the_horizon_is_refused() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "a year from now",
                "run_at": in_seconds(3600)?,
                "text": "delivered much later",
                "ttl_seconds": 31_536_000
            }),
            Some("ene"),
        ))
        .await?;
    assert!(
        output.is_error,
        "a missed firing may not outlive the 24 hour horizon: {}",
        output.text
    );

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "within the hour",
                "run_at": in_seconds(1800)?,
                "text": "delivered soon",
                "ttl_seconds": 3600
            }),
            Some("ene"),
        ))
        .await?;
    assert!(!output.is_error, "{}", output.text);
    Ok(())
}
