//! End-to-end pipeline behavior through the plugin's public contract:
//! masking, blocked apps, quiet hours, dedup, frequency off, and the kinds
//! the hook must never drop.

mod common;

use common::{
    ModelBehavior, StubContext, advance, initialized_plugin, run_hook, shared_clock, stimulus,
};
use ene_domain::safety::StimulusKind;
use ene_domain::types::Urgency;
use ene_plugin_abi::hooks::OnStimulusOutput;
use ene_plugin_abi::host::HostPlugin;
use ene_plugin_perception::PerceptionPlugin;
use jiff::Timestamp;
use serde_json::json;

fn ts(text: &str) -> Timestamp {
    match text.parse() {
        Ok(timestamp) => timestamp,
        Err(error) => panic!("bad timestamp {text}: {error}"),
    }
}

/// Noon UTC: outside the default 23..7 quiet hours in UTC.
fn noon() -> Timestamp {
    ts("2026-01-15T12:00:00Z")
}

fn continue_model() -> ModelBehavior {
    ModelBehavior::Answer("{\"action\":\"continue\"}".to_owned())
}

#[tokio::test]
async fn masking_redacts_secrets_before_the_stimulus_travels() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let output = run_hook(
        &plugin,
        stimulus(
            StimulusKind::PresenceObservation,
            "token=tok-99 and Bearer abc123xyz",
        ),
    )
    .await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected a masking patch, got {output:?}");
    };
    let text = patch.text.expect("masked text");
    assert!(!text.contains("tok-99"), "{text}");
    assert!(!text.contains("abc123xyz"), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");
    assert!(!patch.drop_blobs);
}

#[tokio::test]
async fn a_blocked_app_drops_droppable_kinds_only() {
    let settings = json!({"blocked_apps": [{"name": "chrome"}]});

    // A droppable proactive kind is dropped.
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, settings.clone(), noon()).await;
    let mut observation = stimulus(StimulusKind::PresenceObservation, "window title");
    observation
        .metadata
        .insert("app".to_owned(), json!("Chrome"));
    let output = run_hook(&plugin, observation).await;
    assert_eq!(output, OnStimulusOutput::Drop);

    // The person's own words are never droppable, blocked app or not.
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, settings, noon()).await;
    let mut user_text = stimulus(StimulusKind::UserText, "look at this Chrome window");
    user_text.metadata.insert("app".to_owned(), json!("Chrome"));
    let output = run_hook(&plugin, user_text).await;
    assert_eq!(output, OnStimulusOutput::Continue);
}

#[tokio::test]
async fn frequency_off_drops_proactive_stimuli_but_not_the_person() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, json!({"frequency": "off"}), noon()).await;

    let output = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "event")).await;
    assert_eq!(output, OnStimulusOutput::Drop);
    let output = run_hook(&plugin, stimulus(StimulusKind::TimeIdle, "idle")).await;
    assert_eq!(output, OnStimulusOutput::Drop);

    let output = run_hook(&plugin, stimulus(StimulusKind::UserText, "hello")).await;
    assert_eq!(output, OnStimulusOutput::Continue);
}

#[tokio::test]
async fn quiet_hours_drop_time_idle_and_tag_observations() {
    // 23:30 in Tokyo on Jan 15.
    let evening = ts("2026-01-15T14:30:00Z");
    let context = StubContext::new("Asia/Tokyo", continue_model());
    let plugin = initialized_plugin(context.clone(), json!({}), evening).await;

    let output = run_hook(&plugin, stimulus(StimulusKind::TimeIdle, "idle")).await;
    assert_eq!(output, OnStimulusOutput::Drop);

    let output = run_hook(
        &plugin,
        stimulus(StimulusKind::PresenceObservation, "a window changed"),
    )
    .await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected a quiet-hours patch, got {output:?}");
    };
    assert_eq!(patch.metadata.get("quiet_hours"), Some(&json!(true)));
    assert_eq!(patch.urgency_downgrade, Some(Urgency::Background));
    assert!(
        context.requests().is_empty(),
        "a quiet-hours observation never reaches the triage model"
    );
}

#[tokio::test]
async fn the_same_evening_is_ordinary_hours_in_utc() {
    let evening = ts("2026-01-15T14:30:00Z");
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, json!({}), evening).await;
    let output = run_hook(&plugin, stimulus(StimulusKind::TimeIdle, "idle")).await;
    assert_eq!(output, OnStimulusOutput::Continue);
}

#[tokio::test]
async fn identical_stimuli_dedup_within_the_window() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = PerceptionPlugin::new();
    let (now, read) = shared_clock(noon());
    plugin.set_clock(read);
    plugin
        .initialize(context, json!({}).as_object().cloned().unwrap_or_default())
        .await
        .expect("initialize");

    let first = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "same event")).await;
    assert_eq!(first, OnStimulusOutput::Continue);

    advance(&now, 30);
    let duplicate = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "same event")).await;
    assert_eq!(duplicate, OnStimulusOutput::Drop);

    // A different text is not a duplicate, but the 1 h interval of the
    // default `normal` tier still gates it.
    let other = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "other event")).await;
    assert_eq!(other, OnStimulusOutput::Drop);

    // Past the dedup window and the interval, the same text passes again.
    advance(&now, 3700);
    let again = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "same event")).await;
    assert_eq!(again, OnStimulusOutput::Continue);
}

#[tokio::test]
async fn non_proactive_kinds_skip_the_throttle_entirely() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, json!({"frequency": "off"}), noon()).await;
    // Even repeated, identical user texts are never deduped or dropped.
    for _ in 0..3 {
        let output = run_hook(&plugin, stimulus(StimulusKind::UserText, "again")).await;
        assert_eq!(output, OnStimulusOutput::Continue);
    }
}

#[tokio::test]
async fn an_unknown_frequency_falls_back_to_normal() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, json!({"frequency": "lots"}), noon()).await;
    // `normal` allows the first proactive stimulus of the day.
    let output = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "event")).await;
    assert_eq!(output, OnStimulusOutput::Continue);
}

#[tokio::test]
async fn an_empty_patch_is_a_plain_continue() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let output = run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "plain")).await;
    assert_eq!(output, OnStimulusOutput::Continue);
}
