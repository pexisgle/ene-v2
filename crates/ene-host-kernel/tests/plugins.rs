//! The boundary the core hands a plugin: the call it is given, the refusal it
//! answers, the settings and the stimulus it reads, and the files an erasure
//! must reach.
//!
//! Every test drives the real kernel through its public API and reads only what
//! the plugin was shown or what the host left on disk, so a change that widens
//! what a plugin can do fails here.

#![allow(clippy::expect_used, clippy::unwrap_used)]
#![forbid(unsafe_code)]

mod support;

use ene_domain::{
    id::CompanionId,
    safety::{CallScope, Stimulus, StimulusKind},
    types::{ErrorReason, ModelPriority, Risk, Urgency},
};
use ene_host_kernel::{Kernel, PluginConfig, plugins::PluginRegistry};
use ene_plugin_abi::actions::{ActionError, MEMORY_V1, memory_actions};
use ene_plugin_abi::descriptor::HookEvent;
use ene_plugin_abi::hooks::PromptContribution;
use ene_plugin_abi::model::{LanguageRequest, Message, ToolChoice};
use ene_protocol::{
    control::{ServerControlMessage, TurnPhase},
    http::PutHostSettingsRequest,
};
use ene_store::{CoreStore, credentials::SecretStore};
use serde_json::{Map, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use support::*;

/// The `memory.v1` page every memory route dispatches to, as a plugin declares
/// it.
fn memory_sets() -> BTreeMap<String, Vec<String>> {
    let mut sets = BTreeMap::new();
    sets.insert(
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
    );
    sets
}

#[tokio::test]
async fn a_typed_action_failure_keeps_its_reason_and_field() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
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
            )]),
    );
    let harness =
        Harness::start_with(vec![Arc::new(FakePlugin::provider("fake", "fake")), memory]).await;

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
            "`{action}` names the field it blames: {refused}"
        );
    }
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
        ending(&events).0,
        TurnPhase::Completed,
        "the turn that called the tool finished: {:?}",
        phases(&events)
    );

    let calls = provider.tool_calls();
    assert_eq!(calls.len(), 1, "the head called the pinned tool once");
    assert_eq!(calls[0].name, "memory.remember");
    assert_eq!(
        calls[0].companion_id,
        Some(CompanionId::from(COMPANION)),
        "the tool acts for the companion whose turn asked, not for a guess"
    );
    assert_eq!(
        calls[0].arguments,
        json!({ "text": "we walked by the river" }),
        "the arguments travel unchanged"
    );
    assert!(
        matches!(calls[0].scope, Some(CallScope::DialogueTurn { .. })),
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

/// One schedule coming due, which is a kind a plugin may raise.
fn schedule_due(target: Option<&str>) -> Stimulus {
    Stimulus {
        expires_at: None,
        id: "schedule-morning".to_owned(),
        kind: StimulusKind::ScheduleDue,
        urgency: Urgency::Queue,
        source_client_id: None,
        target_companion_id: target.map(CompanionId::from),
        text: Some("It is standup time.".to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: BTreeMap::new(),
    }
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
        .emit_stimulus(schedule_due(None))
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

    scheduler
        .host()
        .emit_stimulus(schedule_due(Some(COMPANION)))
        .await
        .expect("the declared kind is accepted");

    let events = harness.turn_events().await;
    assert_eq!(
        ending(&events).0,
        TurnPhase::Completed,
        "the companion took the schedule up: {:?}",
        phases(&events)
    );
    let asked = provider.requests().pop().expect("the model was asked");
    assert!(
        asked
            .messages
            .iter()
            .any(|message| message_text(message).contains("It is standup time.")),
        "the schedule reaches the turn it woke: {:?}",
        asked.messages
    );
}

#[tokio::test]
async fn erasing_the_history_takes_plugin_conversation_files_and_keeps_settings() {
    let folder = tempfile::tempdir().expect("a folder");
    let store = CoreStore::open(folder.path()).await.expect("store");
    let registry = Arc::new(
        PluginRegistry::load(store.clone(), SecretStore::memory())
            .await
            .expect("registry"),
    );
    let kernel = Kernel::new(store.clone(), SecretStore::memory(), registry)
        .await
        .expect("kernel");
    let skills = Arc::new(FakePlugin::hook("a.skills"));
    kernel
        .register_plugin(skills.clone(), true)
        .await
        .expect("registered");

    let data = store.plugin_data_dir(&skills.id()).expect("a data folder");
    let learned = data.join("skills").join("learned.md");
    let kept = data.join("settings").join("skills").join("user.md");
    std::fs::create_dir_all(learned.parent().expect("the skills folder")).expect("made");
    std::fs::create_dir_all(kept.parent().expect("the settings folder")).expect("made");
    std::fs::write(&learned, "# learned on the way").expect("written");
    std::fs::write(&kept, "# how the person builds").expect("written");

    // The person turns the plugin off, and the erase still has to reach files
    // the plugin is in no position to remove itself.
    kernel
        .configure_plugin(
            &skills.id(),
            PluginConfig {
                settings: Map::new(),
                enabled: false,
                approved_tools: Vec::new(),
            },
            None,
        )
        .await
        .expect("turned off");

    kernel.erase_history(None).await.expect("erased");

    assert!(
        !learned.exists(),
        "a skill the companion learned is conversation data"
    );
    assert!(
        !data.join("skills").exists(),
        "the folder that held it goes with it"
    );
    assert!(
        kept.exists(),
        "the person's own skill stays: `settings/` is not conversation data"
    );
}

#[tokio::test]
async fn a_typed_action_failure_survives_a_context_layer() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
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
            ])
            // A plugin that annotates what it returns must not lose the reason
            // its caller reads: the chain is searched, not only its head.
            .with_context_on_failures(),
    );
    let harness =
        Harness::start_with(vec![Arc::new(FakePlugin::provider("fake", "fake")), memory]).await;

    let cases = [
        (memory_actions::DELETE, ErrorReason::NotFound, None),
        (memory_actions::UPDATE, ErrorReason::ChangedElsewhere, None),
        (
            memory_actions::MIND_UPDATE,
            ErrorReason::InvalidInput,
            Some("emotion"),
        ),
    ];
    for (action, reason, field) in cases {
        let refused = harness
            .kernel
            .dispatch_action_set(MEMORY_V1, action, json!({}))
            .await
            .expect_err("the page refuses");
        assert_eq!(
            refused.reason, reason,
            "`{action}` keeps its reason under a context layer: {refused}"
        );
        assert_eq!(
            refused.field.as_deref(),
            field,
            "`{action}` keeps its field"
        );
    }
}

#[tokio::test]
async fn a_plugin_reads_the_erase_generation_move_on_both_erases() {
    let notes = Arc::new(FakePlugin::hook("a.notes"));
    let harness = Harness::start_with(vec![
        Arc::new(FakePlugin::provider("fake", "fake")),
        notes.clone(),
    ])
    .await;
    let host = notes.host();

    let started = host.erase_generation();
    harness
        .kernel
        .erase_history(None)
        .await
        .expect("the history is erased");
    let erased = host.erase_generation();
    assert!(
        erased > started,
        "an erase of the history moves the generation on: {started} -> {erased}"
    );

    harness
        .kernel
        .put_companion(companion_named("mio"), 0)
        .await
        .expect("a second companion");
    harness
        .kernel
        .delete_companion(&CompanionId::from("mio"), true)
        .await
        .expect("the companion is deleted");
    assert!(
        host.erase_generation() > erased,
        "deleting a companion moves it too, so a stale write is discarded: {erased} -> {}",
        host.erase_generation()
    );
}

#[tokio::test]
async fn a_stimulus_raised_while_erasing_fails_fast_instead_of_waiting() {
    // A plugin that raises a stimulus from `on_history_erased` would otherwise
    // wait for the loop the erase has paused, time its hook out, and turn the
    // erasure into a partial one.
    let scheduler = Arc::new(
        FakePlugin::hook("a.schedule")
            .registering_on(&[HookEvent::OnHistoryErased], false, 100)
            .with_stimulus_sources()
            .emitting_on_erase(),
    );
    let harness = Harness::start_with(vec![
        Arc::new(FakePlugin::provider("fake", "fake")),
        scheduler.clone(),
    ])
    .await;

    let erased = tokio::time::timeout(Duration::from_secs(5), harness.kernel.erase_history(None))
        .await
        .expect("the erase never waits on the hook it is running");

    assert!(
        erased.is_ok(),
        "the erase is complete, not partial: {:?}",
        erased.err()
    );
    let results = scheduler.erase_emit_results();
    assert_eq!(results.len(), 1, "the hook tried once: {results:?}");
    assert!(
        results[0].contains("being erased"),
        "the attempt is refused by name, so the plugin knows why: {results:?}"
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
        .emit_stimulus(schedule_due(None))
        .await
        .expect("the untargeted stimulus is accepted");

    let mut frames = harness.turn_events().await;
    assert_eq!(
        ending(&frames).0,
        TurnPhase::Completed,
        "one companion answered: {:?}",
        phases(&frames)
    );
    // Nothing else may start: a second loop woken by the same stimulus would
    // arrive a moment later.
    tokio::time::sleep(Duration::from_millis(100)).await;
    frames.extend(harness.waiting());

    let woken: BTreeSet<String> = frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::TurnState(state) => Some(state.companion_id.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        woken,
        BTreeSet::from([COMPANION.to_owned()]),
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
    // The companion's own override of the decision slot wins over the
    // host-wide assignment every companion shares.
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
    assert_eq!(
        request.temperature,
        Some(0.3),
        "the temperature the plugin asked for reaches the provider"
    );
    assert_eq!(
        request.model, "companion-model",
        "the companion the plugin named got its own override, not the shared assignment"
    );
    assert_eq!(request.companion_id, Some(CompanionId::from(COMPANION)));
}

/// The tools one plugin's saved state says the person approved.
fn approved_tools(harness: &Harness, plugin_id: &ene_domain::id::PluginId) -> Vec<String> {
    harness
        .kernel
        .list_plugins()
        .into_iter()
        .find(|view| &view.descriptor.id == plugin_id)
        .map(|view| view.approved_tools)
        .expect("a known plugin")
}

#[tokio::test]
async fn a_bundled_tools_approval_is_granted_once_and_never_restored() {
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
        vec!["memory.remember".to_owned()],
        "a bundled tool starts approved"
    );

    // The person takes the approval away.
    harness
        .kernel
        .configure_plugin(
            &plugin_id,
            PluginConfig {
                settings: Map::new(),
                enabled: true,
                approved_tools: Vec::new(),
            },
            None,
        )
        .await
        .expect("the approval is removed");

    // A restart meets the same tool name again and leaves the choice alone.
    harness.restart(vec![provider]).await;
    assert_eq!(
        approved_tools(&harness, &plugin_id),
        Vec::<String>::new(),
        "a removed approval is not restored by the next start"
    );
}

#[tokio::test]
async fn a_tool_name_the_host_has_never_met_is_approved_once_more() {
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
    harness
        .kernel
        .configure_plugin(
            &plugin_id,
            PluginConfig {
                settings: Map::new(),
                enabled: true,
                approved_tools: Vec::new(),
            },
            None,
        )
        .await
        .expect("the approval is removed");

    // The next version adds a tool the host has never seen.
    let updated = Arc::new(FakePlugin::provider("fake", "fake").with_tools(vec![
        head_tool("memory.remember", false, Risk::ReadOnly, false),
        head_tool("memory.forget", false, Risk::ReadOnly, false),
    ]));
    harness.restart(vec![updated]).await;
    assert_eq!(
        approved_tools(&harness, &plugin_id),
        vec!["memory.forget".to_owned()],
        "only the new name is approved, so the removed one stays removed"
    );
}

#[tokio::test]
async fn a_failing_before_turn_hook_keeps_the_prefix_the_model_cached() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .registering_on(&[HookEvent::BeforeTurn], false, 100)
            .contributing(vec![PromptContribution {
                static_prefix: Some("覚えていること: 川を歩いた".to_owned()),
                dynamic_tail: None,
            }])
            .failing_hooks_in(vec![false, true, true]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory]).await;

    harness.exchange("やあ").await;
    harness.exchange("どうしたっけ").await;

    let requests = provider.requests();
    let last = requests.last().expect("the answer was asked for");
    let asked = last
        .messages
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        asked.contains("覚えていること: 川を歩いた"),
        "the prefix of the failed hook is still there, so the cache holds: {asked}"
    );
}

#[tokio::test]
async fn erasing_the_history_forgets_the_kept_prefix() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .registering_on(&[HookEvent::BeforeTurn], false, 100)
            .contributing(vec![PromptContribution {
                static_prefix: Some("覚えていること: 川を歩いた".to_owned()),
                dynamic_tail: None,
            }])
            .failing_hooks_in(vec![false, true]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory]).await;

    harness.exchange("やあ").await;
    harness
        .kernel
        .erase_history(None)
        .await
        .expect("the history is erased");
    harness.exchange("はじめまして").await;

    let requests = provider.requests();
    let last = requests.last().expect("the answer was asked for");
    let asked = last
        .messages
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !asked.contains("川を歩いた"),
        "a prefix that describes an erased history is not handed back: {asked}"
    );
}
