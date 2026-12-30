//! The head-pinned `schedule` tool: it binds the calling companion from
//! `PluginToolCall`, scopes list, create and cancel to that companion, and tells
//! the person's own schedules from the companion's: a turn the person's words
//! started may create and cancel anything of that companion's, while the
//! companion's own turn is held to the self-schedule guardrails and cancels only
//! its own.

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
    run_at: String,
    companion: &str,
    asked_by_person: bool,
) -> anyhow::Result<ToolCallOutput> {
    extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "a reminder",
                "run_at": run_at,
                "text": "remember this"
            }),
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
            true,
        ))
        .await?;
    assert!(!output.is_error, "{}", output.text);
    let id = id_of(&output)?;

    let stored = host
        .stored(&format!("schedule/{id}"))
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
    assert!(!own.is_error, "{}", own.text);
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
    assert!(host.stored(&format!("schedule/{id}")).is_some());

    let deleted = extension
        .call_tool(call(
            json!({ "action": "delete", "id": id }),
            Some("ene"),
            true,
        ))
        .await?;
    assert!(!deleted.is_error, "{}", deleted.text);
    assert!(host.stored(&format!("schedule/{id}")).is_none());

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
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for asked_by_person in [true, false] {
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
        let output = extension
            .call_tool(call(arguments, Some("ene"), true))
            .await?;
        assert!(output.is_error, "expected a tool error for {described}");
    }
    Ok(())
}

#[tokio::test]
async fn a_self_schedule_is_guardrailed() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // A repeating cron is refused: a self-schedule is one-shot.
    let output = create(extension, "0 9 * * *".to_owned(), "ene", false).await?;
    assert!(output.is_error, "a cron must be refused: {}", output.text);
    assert!(
        output.text.contains("one-shot"),
        "the refusal says what to change: {}",
        output.text
    );

    // Beyond 24 hours is refused.
    let output = create(extension, in_seconds(25 * 3600)?, "ene", false).await?;
    assert!(
        output.is_error,
        "a schedule beyond 24h must be refused: {}",
        output.text
    );
    assert!(
        output.text.contains("24 hours"),
        "the refusal says what to change: {}",
        output.text
    );

    // In the past is refused.
    let output = create(extension, in_seconds(-60)?, "ene", false).await?;
    assert!(
        output.is_error,
        "a schedule in the past must be refused: {}",
        output.text
    );

    // Three within 24 hours pass; the fourth active one is refused.
    for hours in [1_i64, 2, 3] {
        let output = create(extension, in_seconds(hours * 3600)?, "ene", false).await?;
        assert!(
            !output.is_error,
            "{hours}h ahead should pass: {}",
            output.text
        );
        let stored = host
            .stored(&format!("schedule/{}", id_of(&output)?))
            .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
        assert_eq!(
            stored["proactive"],
            json!(true),
            "a self-schedule is marked as the companion's own"
        );
    }
    let output = create(extension, in_seconds(4 * 3600)?, "ene", false).await?;
    assert!(
        output.is_error,
        "a fourth active schedule must be refused: {}",
        output.text
    );
    assert!(
        output.text.contains('3'),
        "the refusal says what to change: {}",
        output.text
    );

    // The limit is per companion: another companion still may.
    let output = create(extension, in_seconds(5 * 3600)?, "other", false).await?;
    assert!(
        !output.is_error,
        "another companion has its own three: {}",
        output.text
    );
    Ok(())
}

#[tokio::test]
async fn the_person_may_schedule_anything() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // A repeating schedule, two days out, and as many as the person likes.
    for (index, run_at) in [
        "0 9 * * *".to_owned(),
        in_seconds(48 * 3600)?,
        in_seconds(72 * 3600)?,
        in_seconds(96 * 3600)?,
        in_seconds(120 * 3600)?,
    ]
    .into_iter()
    .enumerate()
    {
        let output = create(extension, run_at, "ene", true).await?;
        assert!(
            !output.is_error,
            "the person's schedule {index} must be accepted: {}",
            output.text
        );
        let stored = host
            .stored(&format!("schedule/{}", id_of(&output)?))
            .ok_or_else(|| anyhow::anyhow!("the schedule was not stored"))?;
        assert_eq!(
            stored["proactive"],
            json!(false),
            "the person's schedule is not the companion's own"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_self_made_turn_changes_only_its_own_self_schedules() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let context = host.context();
    // The person's own schedule, bound to the same companion.
    schedule::save_schedule(
        &context,
        NewSchedule {
            id: Some("persons-own".to_owned()),
            title: "the person's".to_owned(),
            run_at: "2026-01-16T09:00:00Z".to_owned(),
            text: "kept".to_owned(),
            ttl_seconds: None,
            enabled: true,
            companion_id: Some(CompanionId::from("ene")),
            proactive: false,
        },
        Timestamp::now(),
    )
    .await?;

    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // The companion's own turn may not cancel what the person set.
    let refused = extension
        .call_tool(call(
            json!({ "action": "delete", "id": "persons-own" }),
            Some("ene"),
            false,
        ))
        .await?;
    assert!(
        refused.is_error,
        "a self-made turn keeps the person's schedule: {}",
        refused.text
    );
    let kept = host.stored("schedule/persons-own");
    assert!(kept.is_some());

    // Nor may it write over it by reusing its id.
    let overwritten = extension
        .call_tool(call(
            json!({
                "action": "create",
                "id": "persons-own",
                "title": "mine now",
                "run_at": in_seconds(3600)?,
                "text": "replaced"
            }),
            Some("ene"),
            false,
        ))
        .await?;
    assert!(
        overwritten.is_error,
        "a self-made turn never rewrites the person's schedule: {}",
        overwritten.text
    );
    assert_eq!(host.stored("schedule/persons-own"), kept);

    // Its own self-schedule it may cancel.
    let own = create(extension, in_seconds(3600)?, "ene", false).await?;
    assert!(!own.is_error, "{}", own.text);
    let id = id_of(&own)?;
    let cancelled = extension
        .call_tool(call(
            json!({ "action": "delete", "id": id }),
            Some("ene"),
            false,
        ))
        .await?;
    assert!(!cancelled.is_error, "{}", cancelled.text);
    assert!(host.stored(&format!("schedule/{id}")).is_none());

    // The person's turn may cancel their own.
    let by_person = extension
        .call_tool(call(
            json!({ "action": "delete", "id": "persons-own" }),
            Some("ene"),
            true,
        ))
        .await?;
    assert!(!by_person.is_error, "{}", by_person.text);
    assert!(host.stored("schedule/persons-own").is_none());
    Ok(())
}

#[tokio::test]
async fn concurrent_self_schedules_stop_at_three() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    for hours in [1_i64, 2] {
        let output = create(extension, in_seconds(hours * 3600)?, "ene", false).await?;
        assert!(!output.is_error, "{}", output.text);
    }

    // Two turns of the same companion save at the same instant: the count check
    // and the save cannot interleave, so only one of them finds room.
    let (first, second) = tokio::join!(
        create(extension, in_seconds(3 * 3600)?, "ene", false),
        create(extension, in_seconds(4 * 3600)?, "ene", false),
    );
    let (first, second) = (first?, second?);
    assert!(
        first.is_error != second.is_error,
        "exactly one of two concurrent self-schedules must be refused: {} / {}",
        first.text,
        second.text
    );

    let active = host
        .keys()
        .into_iter()
        .filter(|key| key.starts_with("schedule/"))
        .count();
    assert_eq!(
        active, 3,
        "two concurrent saves never exceed three: {active}"
    );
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
                true,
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
            false,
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
            false,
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
async fn a_self_schedule_fires_for_its_companion() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let output = create(extension, in_seconds(3600)?, "ene", false).await?;
    assert!(!output.is_error, "{}", output.text);
    let id = id_of(&output)?;

    // The firing it holds is delivered to the companion that made it.
    let due = Timestamp::now().checked_add(SignedDuration::from_secs(3_600))?;
    assert_eq!(plugin.check_due_at(due).await?, 1, "one schedule fired");
    let emitted = host.emitted();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].kind, StimulusKind::ScheduleDue);
    assert_eq!(
        emitted[0].target_companion_id,
        Some(CompanionId::from("ene")),
        "the stimulus reaches the companion that scheduled it: {id}"
    );
    assert_eq!(emitted[0].text.as_deref(), Some("remember this"));
    assert_eq!(
        emitted[0].metadata.get("proactive"),
        Some(&json!(true)),
        "the host learns this firing was the companion's own"
    );
    Ok(())
}

#[tokio::test]
async fn a_proactive_flag_the_model_still_sends_is_ignored() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    // The old opt-out is no longer part of the schema, and passing it changes
    // nothing: a self turn is still guardrailed.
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
            false,
        ))
        .await?;
    assert!(
        output.is_error,
        "a cron is refused however the call is flagged: {}",
        output.text
    );
    Ok(())
}

#[tokio::test]
async fn a_self_delivery_window_beyond_the_horizon_is_refused() -> anyhow::Result<()> {
    let host = MockHost::with_timezone("UTC");
    let plugin = initialized_plugin(&host).await?;
    let extension = extension_of(&plugin)?;

    let output = extension
        .call_tool(call(
            json!({
                "action": "create",
                "title": "a year of delivery",
                "run_at": in_seconds(3600)?,
                "text": "delivered much later",
                "ttl_seconds": 31_536_000
            }),
            Some("ene"),
            false,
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
            false,
        ))
        .await?;
    assert!(!output.is_error, "{}", output.text);
    Ok(())
}
