//! The boundary the core hands a plugin: the call it is given, the refusal it
//! answers, the page and the settings it declares, and the index it shares.

#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on setup failure"
)]

mod support;

use ene_domain::{
    id::{CompanionId, PluginId},
    types::{ErrorReason, ModelPriority, Risk},
};
use ene_host_kernel::{PluginConfig, plugins::PluginHealth};
use ene_plugin_abi::{
    actions::{ActionError, MEMORY_V1, memory_actions},
    descriptor::{DataClass, HookEvent},
    hooks::PromptContribution,
    host::IndexQuery,
    model::{LanguageRequest, Message, ToolChoice},
};
use ene_protocol::{
    control::{ServerControlMessage, TurnPhase},
    http::PutHostSettingsRequest,
};
use serde_json::{Map, json};
use std::{collections::BTreeMap, sync::Arc};
use support::*;

/// The configuration a settings screen sends for one plugin.
fn config(values: serde_json::Value, enabled: bool) -> PluginConfig {
    PluginConfig {
        settings: settings(values),
        enabled,
        approved_tools: Vec::new(),
    }
}

/// The `memory.v1` page every memory route dispatches to, as a plugin declares
/// it.
fn memory_sets() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([(
        MEMORY_V1.to_owned(),
        [
            memory_actions::LIST,
            memory_actions::UPDATE,
            memory_actions::DELETE,
            memory_actions::MIND_GET,
            memory_actions::MIND_UPDATE,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
    )])
}

/// A memory plugin whose four actions refuse, and whose `list` breaks without a
/// type of its own.
fn refusing_memory(contextual: bool) -> Arc<FakePlugin> {
    let plugin = FakePlugin::hook("a.memory")
        .with_action_sets(memory_sets())
        .refusing_actions(vec![
            (
                memory_actions::DELETE,
                ActionError::not_found("that memory is gone"),
            ),
            (
                memory_actions::UPDATE,
                ActionError::changed_elsewhere("someone else edited it"),
            ),
            (
                memory_actions::MIND_UPDATE,
                ActionError::invalid("emotion", "an emotion is one word"),
            ),
            (
                memory_actions::MIND_GET,
                ActionError::invalid_input("the request named no companion"),
            ),
        ])
        .breaking_actions(vec![(
            memory_actions::LIST,
            "the memory store is unreadable",
        )]);
    let plugin = if contextual {
        plugin.with_context_on_failures()
    } else {
        plugin
    };
    Arc::new(plugin)
}

#[tokio::test]
async fn a_typed_action_failure_keeps_its_reason_and_field() {
    let cases = [
        (memory_actions::DELETE, ErrorReason::NotFound, None),
        (memory_actions::UPDATE, ErrorReason::ChangedElsewhere, None),
        (
            memory_actions::MIND_UPDATE,
            ErrorReason::InvalidInput,
            Some("emotion"),
        ),
        (
            memory_actions::MIND_GET,
            ErrorReason::InvalidInput,
            Some("params"),
        ),
        (memory_actions::LIST, ErrorReason::Unavailable, None),
    ];
    for contextual in [false, true] {
        let memory = refusing_memory(contextual);
        let harness = Harness::start_with(vec![memory]).await;

        for (action, reason, field) in cases {
            let refused = harness
                .kernel
                .dispatch_action_set(MEMORY_V1, action, json!({}))
                .await
                .expect_err("the page refuses");
            assert_eq!(refused.reason, reason, "`{action}` answers {reason:?}");
            assert_eq!(
                refused.field.as_deref(),
                field,
                "`{action}` names the field it blames, even under a context layer: {refused}"
            );
        }
    }
}

#[tokio::test]
async fn a_resource_page_reaches_the_plugin_that_declares_it() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let alone = Harness::start_with(vec![provider.clone()]).await;
    let refused = alone
        .kernel
        .dispatch_action_set("memory.v1", "memory.list", json!({}))
        .await
        .expect_err("nothing provides memory.v1");
    assert_eq!(refused.reason, ErrorReason::PluginDisabled);
    assert!(refused.message.contains("memory.v1"), "{refused}");

    let memory = Arc::new(FakePlugin::hook("ene.memory").with_action_sets(memory_sets()));
    let harness = Harness::start_with(vec![provider, memory.clone()]).await;
    assert_eq!(
        harness
            .kernel
            .dispatch_action_set("memory.v1", "memory.list", json!({ "limit": 10 }))
            .await
            .expect("the declaring plugin answers"),
        json!({ "ok": true })
    );
    let undeclared = harness
        .kernel
        .dispatch_action_set("memory.v1", "memory.reindex", json!({}))
        .await
        .expect_err("the plugin does not declare that action");
    assert_eq!(undeclared.reason, ErrorReason::PluginDisabled);

    harness
        .kernel
        .configure_plugin(&memory.id(), config(json!({}), false), None)
        .await
        .expect("the person turns it off");
    let off = harness
        .kernel
        .dispatch_action_set("memory.v1", "memory.list", json!({}))
        .await
        .expect_err("a plugin the person turned off answers nothing");
    assert_eq!(off.reason, ErrorReason::PluginDisabled);
}

#[tokio::test]
async fn a_head_pinned_tool_is_told_which_companion_asked() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_tools(vec![head_tool(
                "memory.remember",
                false,
                Risk::ReadOnly,
                false,
            )])
            .with_script(vec![
                Step::Tool {
                    name: "memory.remember",
                    arguments: json!({ "text": "we walked by the river" }),
                },
                Step::Text(vec!["おぼえたよ"]),
            ]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    harness.send("川を歩いたの、覚えておいて").await;

    let events = harness.turn_events().await;

    assert_eq!(
        phase(&events),
        TurnPhase::Completed,
        "{:?}",
        phases(&events)
    );
    let calls = provider.tool_calls();
    assert_eq!(calls.len(), 1, "the head called the pinned tool once");
    assert_eq!(calls[0].name, "memory.remember");
    assert_eq!(
        calls[0].companion_id,
        Some(CompanionId::from(COMPANION)),
        "the tool acts for the companion whose turn asked"
    );
    assert_eq!(
        calls[0].arguments,
        json!({ "text": "we walked by the river" })
    );
    assert!(
        matches!(
            calls[0].scope,
            Some(ene_domain::safety::CallScope::DialogueTurn { .. })
        ),
        "the call is still scoped to the turn it came from: {:?}",
        calls[0].scope
    );
}

#[tokio::test]
async fn a_plugin_reads_the_timezone_the_host_saved() {
    let notes = Arc::new(FakePlugin::hook("a.notes"));
    let harness = Harness::start_with(vec![
        Arc::new(FakePlugin::provider("fake", "fake")),
        notes.clone(),
    ])
    .await;
    harness
        .kernel
        .put_host_settings(PutHostSettingsRequest {
            timezone: "Asia/Tokyo".to_owned(),
            lan_direct_enabled: false,
            revision: 0,
        })
        .await
        .expect("Tokyo is a timezone");

    assert_eq!(
        notes
            .host()
            .host_timezone()
            .await
            .expect("the host answers"),
        "Asia/Tokyo",
        "a plugin reads the same row the person saved, so a schedule means the same day"
    );
}

#[tokio::test]
async fn only_a_declared_stimulus_source_reaches_a_companion() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["予定の時間だよ"])]),
    );
    let scheduler = Arc::new(FakePlugin::hook("a.schedule").with_stimulus_sources());
    let quiet = Arc::new(FakePlugin::hook("b.quiet"));
    let mut harness =
        Harness::start_with(vec![provider.clone(), scheduler.clone(), quiet.clone()]).await;

    let undeclared = quiet
        .host()
        .emit_stimulus(stimulus_of("schedule-morning"))
        .await
        .expect_err("a plugin that declared no stimulus sources may raise none");
    assert!(
        undeclared.to_string().contains("stimulus_sources"),
        "the refusal says what is missing: {undeclared}"
    );
    let forged = scheduler
        .host()
        .emit_stimulus(typed("utterance-1", "やあ"))
        .await
        .expect_err("a plugin may not put words in the person's mouth");
    assert!(
        forged.to_string().contains("only the host raises"),
        "the refusal names the kinds a plugin may not raise: {forged}"
    );

    let mut due = stimulus_of("schedule-morning");
    due.target_companion_id = Some(CompanionId::from(COMPANION));
    scheduler
        .host()
        .emit_stimulus(due)
        .await
        .expect("the declared kind is accepted");

    let events = harness.turn_events().await;
    assert_eq!(
        phase(&events),
        TurnPhase::Completed,
        "{:?}",
        phases(&events)
    );
    assert!(
        asked(&provider.requests().pop().expect("the model was asked"))
            .contains("It is standup time."),
        "the schedule reaches the turn it woke"
    );
}

#[tokio::test]
async fn an_untargeted_plugin_stimulus_reaches_one_companion() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["予定の時間だよ"]),
        Step::Text(vec!["こちらも動いたよ"]),
    ]));
    let scheduler = Arc::new(FakePlugin::hook("a.schedule").with_stimulus_sources());
    let mut harness = Harness::start_with(vec![provider, scheduler.clone()]).await;
    // A second companion with its own loop: one stimulus must not wake both.
    harness
        .kernel
        .put_companion(companion_named("mio"), 0)
        .await
        .expect("a second companion");
    harness
        .kernel
        .connect_client(hello())
        .await
        .expect("the second companion is on the client");

    scheduler
        .host()
        .emit_stimulus(stimulus_of("schedule-morning"))
        .await
        .expect("the untargeted stimulus is accepted");

    let mut frames = harness.turn_events().await;
    assert_eq!(
        phase(&frames),
        TurnPhase::Completed,
        "{:?}",
        phases(&frames)
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    frames.extend(harness.waiting());
    let woken: std::collections::BTreeSet<String> = frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::TurnState(state) => Some(state.companion_id.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        woken,
        std::collections::BTreeSet::from([COMPANION.to_owned()]),
        "an untargeted stimulus goes to one companion, not to every loop"
    );
}

#[tokio::test]
async fn a_plugin_with_a_malformed_id_is_refused() {
    let harness = Harness::start_with(vec![Arc::new(FakePlugin::provider("fake", "fake"))]).await;

    let refused = harness
        .kernel
        .register_plugin(Arc::new(FakePlugin::hook("../bad")), false)
        .await
        .expect_err("a plugin id may not walk out of its namespace");

    assert_eq!(refused.reason, ErrorReason::InvalidInput);
    assert_eq!(
        refused.field.as_deref(),
        Some("plugin_id"),
        "the refusal names what is wrong: {refused}"
    );
    assert!(
        harness
            .plugins
            .views()
            .iter()
            .all(|view| view.descriptor.id.as_str() != "../bad"),
        "nothing was recorded under the refused id"
    );
}

#[tokio::test]
async fn a_plugins_language_call_carries_its_schema_temperature_and_companion() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start(provider.clone()).await;
    // The companion's own override of the decision slot wins over the host-wide
    // assignment every companion shares.
    harness
        .save_assignments(vec![
            assignment("language", "test-model"),
            ene_host_kernel::models::StoredModelAssignment {
                companion_id: Some(CompanionId::from(COMPANION)),
                ..assignment("decision", "companion-model")
            },
        ])
        .await;
    let schema = json!({
        "type": "object",
        "properties": { "allow": { "type": "boolean" } },
        "required": ["allow"],
    });

    provider
        .host()
        .model_language(
            LanguageRequest {
                model: "decision".to_owned(),
                messages: vec![Message::user("この呼び出しは許可してよい？")],
                tools: Vec::new(),
                tool_choice: ToolChoice::Auto,
                output_schema: Some(schema.clone()),
                reasoning: None,
                max_tokens: None,
                temperature: Some(0.3),
                priority: ModelPriority::Work,
                local_only: false,
                cache_prefix_end: None,
                companion_id: Some(CompanionId::from(COMPANION)),
            },
            None,
        )
        .await
        .expect("the model answers");

    let request = provider.requests().remove(0);
    assert_eq!(
        request.output_schema,
        Some(schema),
        "the schema the plugin asked for reaches the provider"
    );
    assert_eq!(request.temperature, Some(0.3), "so does the temperature");
    assert_eq!(
        request.model, "companion-model",
        "the companion the plugin named got its own override, not the shared assignment"
    );
    assert_eq!(request.companion_id, Some(CompanionId::from(COMPANION)));
}

/// The tools one plugin's saved state says the person approved.
fn approved_tools(harness: &Harness, plugin_id: &PluginId) -> Vec<String> {
    harness
        .kernel
        .list_plugins()
        .into_iter()
        .find(|view| &view.descriptor.id == plugin_id)
        .map(|view| view.approved_tools)
        .expect("a known plugin")
}

#[tokio::test]
async fn a_tool_approval_is_granted_once_and_never_restored() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_tools(vec![head_tool(
            "memory.remember",
            false,
            Risk::ReadOnly,
            false,
        )]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    let plugin_id = provider.id();
    assert_eq!(
        approved_tools(&harness, &plugin_id),
        ["memory.remember"],
        "a bundled tool starts approved"
    );
    harness
        .kernel
        .configure_plugin(&plugin_id, config(json!({}), true), None)
        .await
        .expect("the approval is removed");

    // A restart meets the same tool name again and leaves the choice alone.
    harness.restart(vec![provider]).await;
    assert!(
        approved_tools(&harness, &plugin_id).is_empty(),
        "a removed approval is not restored by the next start"
    );

    // The next version adds a tool the host has never seen.
    harness
        .restart(vec![Arc::new(
            FakePlugin::provider("fake", "fake").with_tools(vec![
                head_tool("memory.remember", false, Risk::ReadOnly, false),
                head_tool("memory.forget", false, Risk::ReadOnly, false),
            ]),
        )])
        .await;
    assert_eq!(
        approved_tools(&harness, &plugin_id),
        ["memory.forget"],
        "only the new name is approved, so the removed one stays removed"
    );
}

#[tokio::test]
async fn a_failing_before_turn_hook_keeps_the_prefix_the_model_cached() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .hearing(&[HookEvent::BeforeTurn])
            .answering(
                Answers::default()
                    .contribution(PromptContribution {
                        static_prefix: Some("覚えていること: 川を歩いた".to_owned()),
                        dynamic_tail: None,
                    })
                    .failing(vec![false, true, true]),
            ),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory]).await;

    harness.exchange("やあ").await;
    harness.exchange("どうしたっけ").await;

    let sent = provider.requests().pop().expect("the answer was asked for");
    let system = message_text(&sent.messages[0]);
    assert!(
        system.contains("覚えていること: 川を歩いた"),
        "the prefix of the failed hook is still there, so the cache holds: {system}"
    );
}

#[tokio::test]
async fn saving_what_the_settings_screen_shows_keeps_a_plugins_secret() {
    let declared = vec![
        field("token", ene_domain::settings::SettingType::Secret, true),
        field("name", ene_domain::settings::SettingType::Text, false),
    ];
    let plugin = Arc::new(FakePlugin::hook("a.search").with_settings(declared));
    let harness = Harness::start_with(vec![plugin.clone()]).await;
    let plugin_id = plugin.id();
    let save = |values: serde_json::Value| {
        harness
            .kernel
            .configure_plugin(&plugin_id, config(values, true), None)
    };

    save(json!({ "token": "t-1", "name": "x" }))
        .await
        .expect("saved");
    let stored = harness
        .store
        .get_record::<serde_json::Value>(
            ene_host_kernel::plugins::KIND_PLUGIN_STATE,
            plugin_id.as_str(),
        )
        .await
        .expect("record read")
        .expect("record exists");
    assert!(
        !stored.value.to_string().contains("t-1"),
        "the plaintext secret leaked into SQLite: {}",
        stored.value
    );
    assert_eq!(stored.value["settings"]["token"], json!(null));

    save(json!({ "token": null, "name": "y" }))
        .await
        .expect("saved again");
    assert_eq!(
        serde_json::Value::Object(plugin.started_with()),
        json!({ "token": "t-1", "name": "y" }),
        "the plugin still starts with its own secret"
    );
    let refused = save(json!({ "token": "", "name": "y" }))
        .await
        .expect_err("removing a required secret is refused");
    assert_eq!(refused.reason, ErrorReason::InvalidInput);
    assert_eq!(
        serde_json::Value::Object(plugin.started_with()),
        json!({ "token": "t-1", "name": "y" })
    );
}

#[tokio::test]
async fn a_plugin_that_starts_again_is_healthy_again() {
    let plugin = Arc::new(
        FakePlugin::hook("a.gate")
            .hearing(&[HookEvent::BeforeTool])
            .critical(),
    );
    plugin
        .refuse_start
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let harness = Harness::start_with(vec![plugin.clone()]).await;
    assert!(
        matches!(
            health(&harness.plugins, &plugin.id()),
            PluginHealth::Tripped { .. }
        ),
        "a plugin that cannot start is tripped"
    );

    plugin
        .refuse_start
        .store(false, std::sync::atomic::Ordering::SeqCst);
    harness
        .kernel
        .configure_plugin(&plugin.id(), config(json!({}), true), None)
        .await
        .expect("configured");

    assert_eq!(
        health(&harness.plugins, &plugin.id()),
        PluginHealth::Healthy
    );
}

#[tokio::test]
async fn a_plugin_that_is_off_or_down_refuses_its_actions() {
    let plugin = Arc::new(FakePlugin::hook("a.dashboard"));
    let harness = Harness::start_with(vec![plugin]).await;
    let id = PluginId::from("a.dashboard");
    harness
        .plugins
        .invoke_action(&id, "refresh", json!({}))
        .await
        .expect("a healthy plugin answers its action");

    harness
        .plugins
        .configure(&id, Map::new(), false, Vec::new(), None)
        .await
        .expect("the person turned it off");
    let off = harness
        .plugins
        .invoke_action(&id, "refresh", json!({}))
        .await
        .expect_err("a plugin that is off takes no action");
    assert_eq!(off.reason, ErrorReason::Conflict);

    harness
        .plugins
        .configure(&id, Map::new(), true, Vec::new(), None)
        .await
        .expect("the person turned it back on");
    harness.plugins.mark_tripped(&id, "the breaker stopped it");
    let down = harness
        .plugins
        .invoke_action(&id, "refresh", json!({}))
        .await
        .expect_err("a tripped plugin takes no action");
    assert_eq!(down.reason, ErrorReason::Unavailable);
}

#[tokio::test]
async fn the_shared_index_answers_short_japanese_and_shares_only_when_asked() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("やあ").await;
    let host = provider.host();
    let companion = CompanionId::from(COMPANION);
    let mut episode = document("episode-1", DataClass::Conversation, "明日の会議は10時から");
    episode.embedding = Some(vec![1.0, 0.0]);
    episode.embedding_space_id = Some("test-space".to_owned());
    host.index_put(episode)
        .await
        .expect("the episode is indexed");
    let mut preference = document("setting-1", DataClass::Settings, "会議の通知は静かにする");
    preference.companion_id = None;
    host.index_put(preference)
        .await
        .expect("the preference is indexed");
    let search = |text: &str| {
        let host = host.clone();
        let text = text.to_owned();
        async move {
            host.index_search(IndexQuery {
                text: Some(text),
                limit: 5,
                ..IndexQuery::default()
            })
            .await
            .expect("the index answers")
        }
    };

    for query in ["会", "会議"] {
        let hits = search(query).await;
        assert!(
            hits.iter().any(|hit| hit.id == "episode-1"),
            "`{query}` finds the episode: {hits:?}"
        );
    }

    // A companion's search reads the shared documents only when it says so.
    let own = host
        .index_search(IndexQuery {
            text: Some("会議".to_owned()),
            embedding: Some(vec![0.9, 0.1]),
            embedding_space_id: Some("test-space".to_owned()),
            companion_id: Some(companion.clone()),
            limit: 5,
            ..IndexQuery::default()
        })
        .await
        .expect("the hybrid search answers");
    assert_eq!(
        own.first().map(|hit| hit.id.as_str()),
        Some("episode-1"),
        "both sides of the hybrid search rank the episode: {own:?}"
    );
    assert!(
        own.iter().all(|hit| hit.id != "setting-1"),
        "a document shared with everyone is left out when it is not asked for: {own:?}"
    );

    let shared = host
        .index_search(IndexQuery {
            text: Some("会議".to_owned()),
            companion_id: Some(companion),
            include_shared: true,
            limit: 5,
            ..IndexQuery::default()
        })
        .await
        .expect("the index answers");
    assert!(
        shared.iter().any(|hit| hit.id == "setting-1"),
        "the shared preference is read alongside the companion's own: {shared:?}"
    );
}
