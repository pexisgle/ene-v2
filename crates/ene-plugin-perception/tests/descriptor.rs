//! The descriptor the host registers: id, flags, model slot, hook
//! subscriptions and settings declarations.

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

    assert_eq!(
        descriptor.hooks.len(),
        2,
        "the stimulus hook and the deletion"
    );
    let hook = &descriptor.hooks[0];
    assert_eq!(hook.event, HookEvent::OnStimulus);
    assert_eq!(
        hook.kinds,
        vec![
            StimulusKind::UserText,
            StimulusKind::PresenceTouch,
            StimulusKind::PresenceObservation,
            StimulusKind::NodeEvent,
            StimulusKind::TimeIdle,
        ],
        "the person's own words are read only to reset the unanswered streak"
    );
    assert!(
        !hook.critical,
        "the watch hook is advisory, never fail-closed"
    );
    assert_eq!(hook.priority, 100);
    assert_eq!(hook.timeout_ms, 10_000);

    let deletion = &descriptor.hooks[1];
    assert_eq!(deletion.event, HookEvent::OnCompanionDeleted);
    assert_eq!(deletion.kinds, Vec::<StimulusKind>::new());
    assert!(!deletion.critical);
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

    // The two overrides are optional: an unset one follows the tier.
    for key in ["min_interval_minutes", "daily_limit"] {
        let override_field = field(&descriptor, key);
        assert_eq!(override_field.kind, SettingType::Number);
        assert_eq!(
            override_field.default_value, None,
            "{key} has no default, so the tier decides"
        );
    }

    let start = field(&descriptor, "quiet_hours_start");
    assert_eq!(start.kind, SettingType::Number);
    assert_eq!(start.default_value, Some(json!(23)));
    let end = field(&descriptor, "quiet_hours_end");
    assert_eq!(end.kind, SettingType::Number);
    assert_eq!(end.default_value, Some(json!(7)));

    let triage = field(&descriptor, "triage_enabled");
    assert_eq!(triage.kind, SettingType::Boolean);
    assert_eq!(triage.default_value, Some(json!(true)));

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

    assert!(
        descriptor
            .settings
            .iter()
            .all(|field| field.key != "dedup_window_seconds"),
        "a repeat is remembered by its hash, not by a window setting"
    );
}

#[test]
fn the_companions_list_declares_its_row() {
    let descriptor = PerceptionPlugin::new().descriptor();
    let companions = field(&descriptor, "companions");
    assert_eq!(companions.kind, SettingType::List);
    let keys: Vec<&str> = companions
        .item_fields
        .iter()
        .map(|field| field.key.as_str())
        .collect();
    assert_eq!(
        keys,
        vec![
            "companion_id",
            "frequency",
            "min_interval_minutes",
            "daily_limit",
            "quiet_hours_start",
            "quiet_hours_end",
        ]
    );

    let id = &companions.item_fields[0];
    assert_eq!(id.kind, SettingType::Text);
    assert!(id.required, "only the companion id is required");

    let frequency = &companions.item_fields[1];
    assert_eq!(frequency.kind, SettingType::Choice);
    assert_eq!(
        frequency.default_value, None,
        "a row that names no tier follows the global one"
    );
    assert_eq!(frequency.choices.len(), 4);

    for field in &companions.item_fields[2..] {
        assert_eq!(field.kind, SettingType::Number, "{}", field.key);
        assert_eq!(field.default_value, None, "{}", field.key);
        assert!(!field.required, "{}", field.key);
    }
}

#[test]
fn the_declared_settings_validate_a_saved_values_map() {
    let descriptor = PerceptionPlugin::new().descriptor();
    let values = json!({
        "frequency": "high",
        "min_interval_minutes": 30,
        "daily_limit": 12,
        "quiet_hours_start": 22,
        "quiet_hours_end": 6,
        "triage_enabled": false,
        "companions": [
            {"companion_id": "mio", "frequency": "low"},
            {
                "companion_id": "ene",
                "min_interval_minutes": 90,
                "daily_limit": 4,
                "quiet_hours_start": 0,
                "quiet_hours_end": 0
            }
        ],
        "masked_patterns": [{"pattern": "secret-\\d+"}],
        "blocked_apps": [{"name": "chrome"}]
    });
    let values = values.as_object().expect("object").clone();
    ene_domain::settings::validate_settings(&descriptor.settings, &values, true)
        .expect("the declared settings accept a well-formed map");

    // A row without its id is refused, because nothing else names it.
    let without_id = json!({"companions": [{"frequency": "low"}]});
    let without_id = without_id.as_object().expect("object").clone();
    assert!(
        ene_domain::settings::validate_settings(&descriptor.settings, &without_id, true).is_err()
    );
}
