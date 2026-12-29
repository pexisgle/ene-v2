//! The descriptor the host registers: id, flags, model slot, hook
//! subscription and settings declarations.

use ene_domain::safety::StimulusKind;
use ene_domain::settings::SettingType;
use ene_domain::types::Modality;
use ene_plugin_abi::descriptor::HookEvent;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_perception::{PLUGIN_ID, PerceptionPlugin};
use serde_json::json;

#[test]
fn the_descriptor_declares_the_perception_contract() {
    let descriptor = PerceptionPlugin::new().descriptor();
    assert_eq!(PLUGIN_ID, "ene.perception");
    assert_eq!(descriptor.id.as_str(), "ene.perception");
    assert!(!descriptor.stores_conversation_data);
    assert!(!descriptor.stimulus_sources);

    assert_eq!(descriptor.model_slots.len(), 1);
    let slot = &descriptor.model_slots[0];
    assert_eq!(slot.id, "attention.triage");
    assert_eq!(slot.modality, Modality::Language);
    assert_eq!(slot.fallback.as_deref(), Some("decision"));
    assert!(!slot.companion_overridable);

    assert_eq!(descriptor.hooks.len(), 1);
    let hook = &descriptor.hooks[0];
    assert_eq!(hook.event, HookEvent::OnStimulus);
    assert_eq!(
        hook.kinds,
        vec![
            StimulusKind::PresenceObservation,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
        ]
    );
    assert!(
        !hook.critical,
        "the watch hook is advisory, never fail-closed"
    );
    assert_eq!(hook.priority, 100);
    assert_eq!(hook.timeout_ms, 10_000);
}

/// Finds one declared setting by key.
fn field<'a>(
    descriptor: &'a ene_plugin_abi::descriptor::PluginDescriptor,
    key: &str,
) -> &'a ene_domain::settings::SettingField {
    descriptor
        .settings
        .iter()
        .find(|field| field.key == key)
        .unwrap_or_else(|| panic!("missing setting {key}"))
}

#[test]
fn the_descriptor_declares_every_setting_with_its_default() {
    let descriptor = PerceptionPlugin::new().descriptor();

    let frequency = field(&descriptor, "frequency");
    assert_eq!(frequency.kind, SettingType::Choice);
    assert_eq!(frequency.default_value, Some(json!("normal")));
    let values: Vec<&str> = frequency
        .choices
        .iter()
        .map(|choice| choice.value.as_str())
        .collect();
    assert_eq!(values, vec!["off", "low", "normal", "high"]);

    let start = field(&descriptor, "quiet_hours_start");
    assert_eq!(start.kind, SettingType::Number);
    assert_eq!(start.default_value, Some(json!(23)));
    let end = field(&descriptor, "quiet_hours_end");
    assert_eq!(end.kind, SettingType::Number);
    assert_eq!(end.default_value, Some(json!(7)));

    let triage = field(&descriptor, "triage_enabled");
    assert_eq!(triage.kind, SettingType::Boolean);
    assert_eq!(triage.default_value, Some(json!(true)));

    let dedup = field(&descriptor, "dedup_window_seconds");
    assert_eq!(dedup.kind, SettingType::Number);
    assert_eq!(dedup.default_value, Some(json!(60)));

    let patterns = field(&descriptor, "masked_patterns");
    assert_eq!(patterns.kind, SettingType::List);
    assert_eq!(patterns.item_fields.len(), 1);
    assert_eq!(patterns.item_fields[0].key, "pattern");
    assert_eq!(patterns.item_fields[0].kind, SettingType::Text);

    let apps = field(&descriptor, "blocked_apps");
    assert_eq!(apps.kind, SettingType::List);
    assert_eq!(apps.item_fields.len(), 1);
    assert_eq!(apps.item_fields[0].key, "name");
    assert_eq!(apps.item_fields[0].kind, SettingType::Text);
}

#[test]
fn the_declared_settings_validate_a_saved_values_map() {
    let descriptor = PerceptionPlugin::new().descriptor();
    let values = json!({
        "frequency": "high",
        "quiet_hours_start": 22,
        "quiet_hours_end": 6,
        "triage_enabled": false,
        "dedup_window_seconds": 120,
        "masked_patterns": [{"pattern": "secret-\\d+"}],
        "blocked_apps": [{"name": "chrome"}]
    });
    let values = values.as_object().expect("object").clone();
    ene_domain::settings::validate_settings(&descriptor.settings, &values, true)
        .expect("the declared settings accept a well-formed map");
}
