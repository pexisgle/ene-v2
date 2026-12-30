#![forbid(unsafe_code)]

//! The one declaration the host registers at startup: what `ene.memory` offers,
//! and how the settings screen and the tool table read it.

use ene_domain::settings::SettingType;
use ene_domain::types::{Modality, Risk, ToolExposure};
use ene_plugin_abi::descriptor::HookEvent;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_memory::{MemoryPlugin, PLUGIN_ID};
use serde_json::json;

#[test]
fn the_descriptor_declares_the_whole_memory_contract() {
    let descriptor = MemoryPlugin::default().descriptor();
    assert_eq!(PLUGIN_ID, "ene.memory");
    assert_eq!(descriptor.id.as_str(), "ene.memory");
    assert!(
        descriptor.stores_conversation_data,
        "memories are conversation data: a history erase must reach them"
    );
    assert!(
        !descriptor.stimulus_sources,
        "the plugin raises no stimulus of its own"
    );
    assert_eq!(descriptor.abi, 1);
}

#[test]
fn the_settings_carry_their_documented_defaults() {
    let descriptor = MemoryPlugin::new().descriptor();
    let keys: Vec<&str> = descriptor
        .settings
        .iter()
        .map(|field| field.key.as_str())
        .collect();
    assert_eq!(
        keys,
        vec![
            "shared_policy",
            "recall_limit",
            "slow_reflection_interval",
            "slow_reflection_days"
        ]
    );

    let policy = &descriptor.settings[0];
    assert_eq!(policy.kind, SettingType::Choice);
    assert_eq!(policy.default_value, Some(json!("objective_facts")));
    let choices: Vec<&str> = policy
        .choices
        .iter()
        .map(|choice| choice.value.as_str())
        .collect();
    assert_eq!(choices, vec!["objective_facts", "none", "broad"]);

    assert_eq!(descriptor.settings[1].kind, SettingType::Number);
    assert_eq!(descriptor.settings[1].default_value, Some(json!(6)));
    assert_eq!(descriptor.settings[2].kind, SettingType::Number);
    assert_eq!(descriptor.settings[2].default_value, Some(json!(10)));
    assert_eq!(
        descriptor.settings[3].kind,
        SettingType::Number,
        "Slow Reflection also runs on a clock"
    );
    assert_eq!(
        descriptor.settings[3].default_value,
        Some(json!(7)),
        "a week without one runs it again"
    );
}

#[test]
fn the_two_model_slots_name_their_fallback_and_who_may_override_them() {
    let descriptor = MemoryPlugin::new().descriptor();
    let slots: Vec<(&str, Modality, Option<&str>, bool)> = descriptor
        .model_slots
        .iter()
        .map(|slot| {
            (
                slot.id.as_str(),
                slot.modality,
                slot.fallback.as_deref(),
                slot.companion_overridable,
            )
        })
        .collect();
    assert_eq!(
        slots,
        vec![
            (
                "memory.reflection",
                Modality::Language,
                Some("language"),
                true
            ),
            (
                "memory.embedding",
                Modality::Embedding,
                Some("embedding"),
                false
            ),
        ]
    );
}

#[test]
fn the_action_sets_are_the_two_the_settings_screen_renders() {
    let descriptor = MemoryPlugin::new().descriptor();
    let memory = descriptor.action_sets.get("memory.v1").expect("memory.v1");
    assert_eq!(
        memory,
        &vec![
            "memory.list".to_owned(),
            "memory.update".to_owned(),
            "memory.delete".to_owned(),
            "mind.get".to_owned(),
            "mind.update".to_owned(),
        ]
    );
    let skills = descriptor.action_sets.get("skill.v1").expect("skill.v1");
    assert_eq!(
        skills,
        &vec![
            "skill.list".to_owned(),
            "skill.get".to_owned(),
            "skill.save".to_owned(),
            "skill.delete".to_owned(),
        ]
    );
    assert_eq!(descriptor.action_sets.len(), 2);
}

#[test]
fn every_hook_is_advisory_with_its_documented_timeout() {
    let descriptor = MemoryPlugin::new().descriptor();
    let hooks: Vec<(HookEvent, bool, i32, u32)> = descriptor
        .hooks
        .iter()
        .map(|hook| (hook.event, hook.critical, hook.priority, hook.timeout_ms))
        .collect();
    assert_eq!(
        hooks,
        vec![
            (HookEvent::BeforeTurn, false, 100, 5_000),
            (HookEvent::OnCompact, false, 100, 180_000),
            (HookEvent::OnHistoryErased, false, 100, 10_000),
            (HookEvent::OnCompanionDeleted, false, 100, 10_000),
        ]
    );
}

#[test]
fn the_three_tools_are_split_between_the_head_and_the_hands() {
    let descriptor = MemoryPlugin::new().descriptor();
    let names: Vec<&str> = descriptor
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(names, vec!["memory", "skill_manage", "context_memory"]);

    let memory = &descriptor.tools[0];
    assert_eq!(memory.exposure, ToolExposure::HeadPinned);
    assert_eq!(memory.risk, Risk::Mutating);
    assert!(!memory.external_io && !memory.command);
    assert_eq!(memory.timeout_ms, Some(3_000));
    assert!(memory.immediate);
    let actions: Vec<&str> = memory.input_schema["properties"]["action"]["enum"]
        .as_array()
        .expect("the action enum")
        .iter()
        .filter_map(|value| value.as_str())
        .collect();
    assert_eq!(
        actions,
        vec!["remember", "search", "update_premise", "set_importance"]
    );

    for tool in &descriptor.tools[1..] {
        assert_eq!(tool.exposure, ToolExposure::Work);
        assert_eq!(tool.risk, Risk::Mutating);
        assert!(!tool.external_io && !tool.command);
        assert!(!tool.immediate);
    }
    let context_actions: Vec<&str> =
        descriptor.tools[2].input_schema["properties"]["action"]["enum"]
            .as_array()
            .expect("the action enum")
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
    assert_eq!(context_actions, vec!["get", "add", "replace", "remove"]);
}

#[test]
fn the_plugin_offers_its_extension_and_no_provider_or_harness() {
    let plugin = MemoryPlugin::new();
    let contract: &dyn HostPlugin = &plugin;
    assert!(contract.extension().is_some());
    assert!(contract.model_provider().is_none());
    assert!(contract.work_harness().is_none());
}
