//! The declaration the host registers and the settings UI reads.

use ene_domain::safety::StimulusKind;
use ene_domain::settings::validate_settings;
use ene_plugin_abi::descriptor::HookEvent;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_perception::PerceptionPlugin;
use serde_json::json;

#[test]
fn the_descriptor_declares_the_perception_contract() {
    let descriptor = PerceptionPlugin::new().descriptor();
    assert_eq!(descriptor.id.as_str(), "ene.perception");
    assert!(!descriptor.stores_conversation_data);
    assert!(!descriptor.stimulus_sources);

    let slot = &descriptor.model_slots[0];
    assert_eq!(slot.id, "attention.triage");
    assert_eq!(slot.fallback.as_deref(), Some("decision"));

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
        "the person's own words are read only to set the streak back"
    );
    assert!(
        !hook.critical,
        "the watch hook is advisory, never fail-closed"
    );
    assert_eq!(descriptor.hooks[1].event, HookEvent::OnCompanionDeleted);
}

#[test]
fn the_declared_settings_accept_a_saved_values_map() {
    let descriptor = PerceptionPlugin::new().descriptor();
    let saved = json!({
        "frequency": "high",
        "min_interval_minutes": 30,
        "daily_limit": 12,
        "quiet_hours_start": 22,
        "quiet_hours_end": 6,
        "triage_enabled": false,
        "companions": [
            {"companion_id": "mio", "frequency": "low"},
            {"companion_id": "ene", "min_interval_minutes": 90, "daily_limit": 4},
        ],
        "masked_patterns": [{"pattern": "secret-\\d+"}],
        "blocked_apps": [{"name": "chrome"}],
    });
    let saved = saved
        .as_object()
        .cloned()
        .expect("the fixture is an object");
    validate_settings(&descriptor.settings, &saved, true)
        .expect("the declared settings accept a well-formed map");

    // A row without its id is refused, because nothing else names it.
    let without_id = json!({"companions": [{"frequency": "low"}]});
    let without_id = without_id.as_object().cloned().expect("an object");
    assert!(validate_settings(&descriptor.settings, &without_id, true).is_err());
}
