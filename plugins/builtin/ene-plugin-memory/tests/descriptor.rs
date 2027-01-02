//! The one declaration the host registers at startup: what `ene.memory` offers to
//! the settings screen and the tool table.

use ene_domain::settings::SettingType;
use ene_domain::types::ToolExposure;
use ene_plugin_abi::host::Extension;
use ene_plugin_memory::{MemoryPlugin, MemorySession, PLUGIN_ID};
use serde_json::{Value, json};

#[test]
fn the_descriptor_declares_the_whole_memory_contract() {
    let descriptor = MemoryPlugin::new().descriptor();
    assert_eq!(descriptor.id.as_str(), PLUGIN_ID);
    assert!(
        descriptor.stores_conversation_data,
        "memories are conversation data: a history erase must reach them"
    );
    assert!(
        !descriptor.stimulus_sources,
        "the plugin raises no stimulus"
    );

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
    assert_eq!(descriptor.settings[0].kind, SettingType::Choice);
    assert_eq!(
        descriptor.settings[0].default_value,
        Some(json!("objective_facts"))
    );
    let choices: Vec<&str> = descriptor.settings[0]
        .choices
        .iter()
        .map(|choice| choice.value.as_str())
        .collect();
    assert_eq!(choices, vec!["objective_facts", "none", "broad"]);
    let defaults: Vec<&Value> = descriptor
        .settings
        .iter()
        .filter_map(|field| field.default_value.as_ref())
        .collect();
    assert_eq!(
        defaults,
        vec![&json!("objective_facts"), &json!(6), &json!(10), &json!(7)],
        "the settings screen shows these defaults"
    );
    let slots: Vec<&str> = descriptor
        .model_slots
        .iter()
        .map(|slot| slot.id.as_str())
        .collect();
    assert_eq!(slots, vec!["memory.reflection", "memory.embedding"]);

    // One tool pinned to the dialogue head, two for the hands, each mutating a
    // typed `action` and nothing outside the process.
    let names: Vec<&str> = descriptor
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(names, vec!["memory", "skill_manage", "context_memory"]);
    assert_eq!(descriptor.tools[0].exposure, ToolExposure::HeadPinned);
    assert!(descriptor.tools[0].immediate);
    for tool in &descriptor.tools[1..] {
        assert_eq!(tool.exposure, ToolExposure::Work, "{}", tool.name);
        assert!(!tool.immediate && !tool.external_io && !tool.command);
    }
    assert!(
        descriptor
            .tools
            .iter()
            .all(|tool| !tool.input_schema["properties"]["action"].is_null())
    );

    // The two typed pages the settings screen renders.
    assert_eq!(
        descriptor.action_sets.get("memory.v1").map(Vec::len),
        Some(5)
    );
    assert_eq!(
        descriptor.action_sets.get("skill.v1").map(Vec::len),
        Some(4)
    );
    assert!(
        descriptor.hooks.iter().all(|hook| !hook.critical),
        "no hook may stop a turn"
    );
    assert!(
        offers_extension::<MemorySession>(None),
        "the session serves its hooks, tools and actions as an Extension"
    );
}

/// Whether `T` implements the [`Extension`] contract the export wires up.
fn offers_extension<T: Extension>(_: Option<&T>) -> bool {
    true
}
