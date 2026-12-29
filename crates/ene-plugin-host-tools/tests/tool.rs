//! The head-pinned `schedule` tool: it binds the calling companion from
//! `PluginToolCall`, scopes list and delete to that companion, and enforces
//! the proactive self-schedule guardrails.

mod common;

use ene_domain::id::CompanionId;
use ene_plugin_abi::host::{Extension, HostPlugin, PluginToolCall};
use ene_plugin_host_tools::HostToolsPlugin;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use common::{MockHost, initialized_plugin};

fn call(arguments: Value, companion: Option<&str>) -> PluginToolCall {
    PluginToolCall {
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

async fn create_proactive(
    extension: &dyn Extension,
    run_at: String,
    companion: &str,
) -> anyhow::Result<ene_plugin_abi::hooks::ToolCallOutput> {
    extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "self reminder",
                "run_at": run_at,
                "text": "remember this",
                "proactive": true
            }),
            Some(companion),
        ))
        .await
}

#[tokio::test]
async fn proactive_schedules_are_guardrailed() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // A repeating cron is refused: proactive schedules are one-shot.
    let output = create_proactive(extension, "0 9 * * *".to_owned(), "ene").await?;
    assert!(output.is_error, "a proactive cron must be refused");

    // Beyond 24 hours is refused.
    let output = create_proactive(extension, in_seconds(25 * 3600)?, "ene").await?;
    assert!(
        output.is_error,
        "a proactive schedule beyond 24h must be refused"
    );

    // In the past is refused.
    let output = create_proactive(extension, in_seconds(-60)?, "ene").await?;
    assert!(
        output.is_error,
        "a proactive schedule in the past must be refused"
    );

    // Three within 24 hours pass; the fourth active one is refused.
    for hours in [1_i64, 2, 3] {
        let output = create_proactive(extension, in_seconds(hours * 3600)?, "ene").await?;
        assert!(
            !output.is_error,
            "{hours}h ahead should pass: {}",
            output.text
        );
    }
    let output = create_proactive(extension, in_seconds(4 * 3600)?, "ene").await?;
    assert!(
        output.is_error,
        "a fourth active proactive schedule must be refused"
    );

    // The limit is per companion: another companion still may.
    let output = create_proactive(extension, in_seconds(5 * 3600)?, "other").await?;
    assert!(
        !output.is_error,
        "another companion has its own three: {}",
        output.text
    );

    // A non-proactive schedule is not counted against the limit.
    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "person schedule",
                "run_at": in_seconds(6 * 3600)?,
                "text": "not proactive"
            }),
            Some("ene"),
        ))
        .await?;
    assert!(!output.is_error, "{}", output.text);
    Ok(())
}

#[tokio::test]
async fn a_proactive_schedule_fires_for_its_companion() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "self reminder",
                "run_at": in_seconds(3600)?,
                "text": "remember this",
                "proactive": true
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
    Ok(())
}
