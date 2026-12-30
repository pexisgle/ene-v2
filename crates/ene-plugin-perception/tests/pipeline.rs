//! End-to-end pipeline behaviour through the plugin's public contract: masking,
//! blocked apps, quiet hours, the frequency check, the atomic spend, the
//! per-companion overrides, the unanswered doubling and the saved budget.

mod common;

use common::{
    ModelBehavior, StubContext, advance, initialized_plugin, plugin_reading, request_images,
    run_hook, shared_clock, stimulus, stimulus_for,
};
use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusKind;
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, OnStimulusOutput};
use ene_plugin_abi::host::Extension;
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

fn drop_model() -> ModelBehavior {
    ModelBehavior::Answer("{\"action\":\"drop\"}".to_owned())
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
async fn a_blocked_app_is_compared_against_the_app_metadata_alone() {
    let settings = json!({"blocked_apps": [{"name": "chrome"}]});

    // `chrome.exe` is the same app as `chrome`.
    for app in ["Chrome", "CHROME", " chrome.exe ", "Chrome.EXE"] {
        let context = StubContext::new("UTC", continue_model());
        let plugin = initialized_plugin(context, settings.clone(), noon()).await;
        let mut observation = stimulus(StimulusKind::PresenceObservation, "window title");
        observation.metadata.insert("app".to_owned(), json!(app));
        assert_eq!(
            run_hook(&plugin, observation).await,
            OnStimulusOutput::Drop,
            "{app} names the blocked app"
        );
    }

    // No substring: a longer or a shorter name is another app.
    for app in ["google chrome", "chromebook", "chrom"] {
        let context = StubContext::new("UTC", continue_model());
        let plugin = initialized_plugin(context, settings.clone(), noon()).await;
        let mut observation = stimulus(StimulusKind::PresenceObservation, "window title");
        observation.metadata.insert("app".to_owned(), json!(app));
        assert_eq!(
            run_hook(&plugin, observation).await,
            OnStimulusOutput::Continue,
            "{app} is not the blocked app"
        );
    }

    // With `app` present the text is not searched: the front window is the
    // whole answer.
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, settings, noon()).await;
    let mut observation = stimulus(
        StimulusKind::PresenceObservation,
        "chrome is mentioned in this text",
    );
    observation
        .metadata
        .insert("app".to_owned(), json!("Terminal"));
    assert_eq!(
        run_hook(&plugin, observation).await,
        OnStimulusOutput::Continue
    );
}

#[tokio::test]
async fn a_blocked_app_in_the_text_must_be_a_whole_word() {
    let settings = json!({"blocked_apps": [{"name": "LINE"}]});

    // A name next to Japanese characters is still that name.
    for text in ["LINEを開いた", "in LINE today", "LINE"] {
        let context = StubContext::new("UTC", continue_model());
        let plugin = initialized_plugin(context, settings.clone(), noon()).await;
        assert_eq!(
            run_hook(&plugin, stimulus(StimulusKind::PresenceObservation, text)).await,
            OnStimulusOutput::Drop,
            "{text} names the blocked app"
        );
    }

    // A longer word is not the app, wherever it stands.
    for text in [
        "the deadline is close",
        "online shopping",
        "an outline of the plan",
    ] {
        let context = StubContext::new("UTC", continue_model());
        let plugin = initialized_plugin(context, settings.clone(), noon()).await;
        assert_eq!(
            run_hook(&plugin, stimulus(StimulusKind::PresenceObservation, text)).await,
            OnStimulusOutput::Continue,
            "{text} does not name the blocked app"
        );
    }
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
async fn quiet_hours_let_a_stimulus_through_as_a_gesture_that_still_counts() {
    // 23:30 in Tokyo on Jan 15, inside the default 23..7 quiet window.
    let evening = ts("2026-01-15T14:30:00Z");
    let context = StubContext::new("Asia/Tokyo", continue_model());
    let plugin = initialized_plugin(context.clone(), json!({}), evening).await;

    let output = run_hook(
        &plugin,
        stimulus(StimulusKind::PresenceObservation, "a window changed"),
    )
    .await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected a gesture patch, got {output:?}");
    };
    assert_eq!(patch.metadata.get("gesture_only"), Some(&json!(true)));
    assert!(
        !patch.metadata.contains_key("quiet_hours"),
        "the quiet hour is not reported as a second flag"
    );
    assert_eq!(
        patch.urgency_downgrade, None,
        "the host shows a gesture, the urgency is unchanged"
    );
    assert_eq!(
        context.requests().len(),
        1,
        "a quiet-hour stimulus is still triaged, like any other"
    );

    // 00:30 JST, still the same quiet night and the same budget: the gesture
    // spent it, so the interval holds.
    let after_midnight = ts("2026-01-15T15:30:00Z");
    let context = StubContext::new("Asia/Tokyo", continue_model());
    let (now, read) = shared_clock(after_midnight);
    let plugin = plugin_reading(context, json!({}), read).await;
    let output = run_hook(
        &plugin,
        stimulus(StimulusKind::PresenceObservation, "a window changed"),
    )
    .await;
    let OnStimulusOutput::Mutate { patch } = output else {
        panic!("expected a gesture patch across midnight, got {output:?}");
    };
    assert_eq!(patch.metadata.get("gesture_only"), Some(&json!(true)));
    advance(&now, 60);
    assert_eq!(
        run_hook(
            &plugin,
            stimulus(StimulusKind::PresenceObservation, "another window changed"),
        )
        .await,
        OnStimulusOutput::Drop,
        "the gesture spent the interval"
    );

    // `time.idle` only asks to speak, which the quiet hour forbids.
    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::TimeIdle, "idle")).await,
        OnStimulusOutput::Drop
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
async fn a_triage_drop_spends_nothing_so_a_useful_event_passes_later() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Script(vec![drop_model(), continue_model()]),
    );
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(context.clone(), json!({}), read).await;

    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "noise")).await,
        OnStimulusOutput::Drop
    );
    advance(&now, 10 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "a real change")).await,
        OnStimulusOutput::Continue,
        "ten minutes later the dropped noise has cost the companion nothing"
    );
    assert_eq!(context.requests().len(), 2);
}

#[tokio::test]
async fn a_stimulus_inside_the_interval_never_reaches_the_model() {
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(context.clone(), json!({}), read).await;

    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "first")).await,
        OnStimulusOutput::Continue
    );
    advance(&now, 30 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "second")).await,
        OnStimulusOutput::Drop
    );
    assert_eq!(
        context.requests().len(),
        1,
        "the frequency check comes before the model call"
    );
}

#[tokio::test]
async fn two_concurrent_stimuli_spend_one_budget() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context.clone(), json!({}), noon()).await;

    let (first, second) = tokio::join!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "first window")),
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "second window")),
    );
    let mut passed = 0;
    for output in [first, second] {
        if output == OnStimulusOutput::Continue {
            passed += 1;
        }
    }
    assert_eq!(passed, 1, "one instant and one budget: only one passes");
    assert_eq!(
        context.requests().len(),
        2,
        "both were triaged before either spent the budget"
    );
}

#[tokio::test]
async fn an_identical_repeat_is_dropped_without_a_model_call() {
    let context = StubContext::new(
        "UTC",
        ModelBehavior::Script(vec![drop_model(), continue_model()]),
    );
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(context.clone(), json!({}), read).await;

    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "noise")).await,
        OnStimulusOutput::Drop
    );
    advance(&now, 5 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "noise")).await,
        OnStimulusOutput::Drop,
        "the same text within ten minutes is a repeat"
    );
    assert_eq!(context.requests().len(), 1, "and it costs no model call");

    // Past the ten minutes the text is read again, and this time it passes.
    advance(&now, 6 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus(StimulusKind::NodeEvent, "noise")).await,
        OnStimulusOutput::Continue
    );
    assert_eq!(context.requests().len(), 2);
}

#[tokio::test]
async fn each_companion_follows_its_own_row() {
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(
        context,
        json!({
            "frequency": "normal",
            "companions": [{"companion_id": "mio", "frequency": "low"}]
        }),
        read,
    )
    .await;

    for companion in ["ene", "mio"] {
        assert_eq!(
            run_hook(
                &plugin,
                stimulus_for(StimulusKind::NodeEvent, "a", companion)
            )
            .await,
            OnStimulusOutput::Continue,
            "{companion} speaks on its own first pass"
        );
    }

    // A touch nobody aimed at one companion sets both streaks back, so what
    // decides the next round is only each row's own interval.
    let mut touch = stimulus_for(StimulusKind::PresenceTouch, "", "ene");
    touch.target_companion_id = None;
    assert_eq!(run_hook(&plugin, touch).await, OnStimulusOutput::Continue);

    // Seventy minutes on, `ene`'s hour has passed and `mio`'s three hours have
    // not.
    advance(&now, 70 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "b", "ene")).await,
        OnStimulusOutput::Continue
    );
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "c", "mio")).await,
        OnStimulusOutput::Drop
    );
}

#[tokio::test]
async fn a_row_interval_and_daily_limit_override_the_tier() {
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(
        context,
        json!({
            "companions": [{
                "companion_id": "ene",
                "min_interval_minutes": 5,
                "daily_limit": 2
            }]
        }),
        read,
    )
    .await;

    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue
    );
    // The streak starts over, so only the row's own five minutes apply.
    assert_eq!(
        run_hook(
            &plugin,
            stimulus_for(StimulusKind::UserText, "ただいま", "ene")
        )
        .await,
        OnStimulusOutput::Continue
    );
    advance(&now, 6 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "b", "ene")).await,
        OnStimulusOutput::Continue,
        "five minutes replace the tier's hour"
    );
    advance(&now, 11 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "c", "ene")).await,
        OnStimulusOutput::Drop,
        "two passes are this row's day"
    );
}

#[tokio::test]
async fn invalid_values_are_ignored_and_the_global_tier_stays() {
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(
        context,
        json!({
            "frequency": "normal",
            "min_interval_minutes": 0,
            "daily_limit": -1,
            "companions": [{
                "companion_id": "ene",
                "frequency": "lots",
                "min_interval_minutes": 0,
                "daily_limit": -1,
                "quiet_hours_start": 25,
                "quiet_hours_end": -1
            }]
        }),
        read,
    )
    .await;

    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue
    );
    advance(&now, 30 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "b", "ene")).await,
        OnStimulusOutput::Drop,
        "an hour is still the tier's interval"
    );
}

#[tokio::test]
async fn a_daily_limit_of_zero_lets_nothing_through() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = plugin_reading(
        context,
        json!({"companions": [{"companion_id": "ene", "daily_limit": 0}]}),
        noon,
    )
    .await;

    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Drop,
        "zero a day is what the person asked for, even on the first stimulus"
    );
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "mio")).await,
        OnStimulusOutput::Continue
    );
}

#[tokio::test]
async fn a_row_tier_of_off_silences_only_that_companion() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = plugin_reading(
        context,
        json!({"companions": [{"companion_id": "ene", "frequency": "off"}]}),
        noon,
    )
    .await;

    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Drop
    );
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "mio")).await,
        OnStimulusOutput::Continue
    );
}

#[tokio::test]
async fn each_unanswered_pass_doubles_the_interval() {
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(context, json!({}), read).await;

    // The tier's hour, then two, then four.
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue
    );
    advance(&now, 121 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "b", "ene")).await,
        OnStimulusOutput::Continue,
        "the first unanswered pass waits two hours"
    );
    advance(&now, 200 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "c", "ene")).await,
        OnStimulusOutput::Drop,
        "the second unanswered pass waits four hours"
    );
    advance(&now, 60 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "d", "ene")).await,
        OnStimulusOutput::Continue,
        "four hours after the second pass"
    );
}

#[tokio::test]
async fn a_person_message_sets_the_streak_back() {
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(context, json!({}), read).await;

    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue
    );
    advance(&now, 121 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "b", "ene")).await,
        OnStimulusOutput::Continue
    );
    // A second pass went unanswered: the next interval would be four hours.
    advance(&now, 65 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "c", "ene")).await,
        OnStimulusOutput::Drop
    );

    // The person speaks, so the hour is back.
    assert_eq!(
        run_hook(
            &plugin,
            stimulus_for(StimulusKind::UserText, "ただいま", "ene")
        )
        .await,
        OnStimulusOutput::Continue
    );
    advance(&now, 60 * 60);
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "d", "ene")).await,
        OnStimulusOutput::Continue,
        "one hour after the last pass and the person's own words"
    );
}

#[tokio::test]
async fn a_touch_without_a_target_resets_every_companion() {
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(context, json!({}), read).await;

    for companion in ["ene", "mio"] {
        assert_eq!(
            run_hook(
                &plugin,
                stimulus_for(StimulusKind::NodeEvent, "a", companion)
            )
            .await,
            OnStimulusOutput::Continue
        );
    }
    advance(&now, 61 * 60);

    let mut touch = stimulus_for(StimulusKind::PresenceTouch, "", "ene");
    touch.target_companion_id = None;
    assert_eq!(run_hook(&plugin, touch).await, OnStimulusOutput::Continue);

    for companion in ["ene", "mio"] {
        assert_eq!(
            run_hook(
                &plugin,
                stimulus_for(StimulusKind::NodeEvent, "b", companion)
            )
            .await,
            OnStimulusOutput::Continue,
            "{companion} speaks after an untargeted touch"
        );
    }
}

#[tokio::test]
async fn a_restart_keeps_the_interval_and_the_daily_count() {
    // The interval: the pass of the first instance still holds the second.
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(context.clone(), json!({}), read).await;
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue
    );
    advance(&now, 30 * 60);
    drop(plugin);

    let read_again = {
        let now = now.clone();
        move || *now.lock()
    };
    let restarted = plugin_reading(context.clone(), json!({}), read_again).await;
    assert_eq!(
        run_hook(
            &restarted,
            stimulus_for(StimulusKind::NodeEvent, "b", "ene")
        )
        .await,
        OnStimulusOutput::Drop,
        "a restart does not reset the interval"
    );
    assert_eq!(
        context.requests().len(),
        1,
        "the restarted plugin still checks the budget first"
    );

    // The daily count: the second instance knows the day is full.
    let context = StubContext::new("UTC", continue_model());
    let (now, read) = shared_clock(noon());
    let plugin = plugin_reading(
        context.clone(),
        json!({"min_interval_minutes": 5, "daily_limit": 1}),
        read,
    )
    .await;
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue
    );
    advance(&now, 10 * 60);
    drop(plugin);

    let read_again = {
        let now = now.clone();
        move || *now.lock()
    };
    let restarted = plugin_reading(
        context,
        json!({"min_interval_minutes": 5, "daily_limit": 1}),
        read_again,
    )
    .await;
    assert_eq!(
        run_hook(
            &restarted,
            stimulus_for(StimulusKind::NodeEvent, "b", "ene")
        )
        .await,
        OnStimulusOutput::Drop,
        "the day's one pass survived the restart"
    );
}

#[tokio::test]
async fn a_saved_budget_that_no_longer_decodes_is_skipped() {
    let context = StubContext::new("UTC", continue_model());
    context.seed("budget/ene", json!("not a budget"));
    context.seed("budget/mio", json!({"last_pass": "soon"}));
    context.seed("something-else", json!({"last_pass": 1}));

    let plugin = plugin_reading(context.clone(), json!({}), noon).await;
    for companion in ["ene", "mio"] {
        assert_eq!(
            run_hook(
                &plugin,
                stimulus_for(StimulusKind::NodeEvent, "a", companion)
            )
            .await,
            OnStimulusOutput::Continue,
            "{companion} starts over after a record it cannot read"
        );
    }
    assert!(
        context.stored().contains_key("budget/ene"),
        "the unreadable record is left alone, not treated as data"
    );
}

#[tokio::test]
async fn deleting_a_companion_forgets_its_budget() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = plugin_reading(context.clone(), json!({}), noon).await;
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue
    );
    assert!(context.stored().contains_key("budget/ene"));

    plugin
        .on_companion_deleted(OnCompanionDeletedInput {
            companion_id: CompanionId::from("ene"),
        })
        .await
        .expect("the deletion hook answers");
    assert!(
        !context.stored().contains_key("budget/ene"),
        "the saved budget goes with the companion"
    );
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "b", "ene")).await,
        OnStimulusOutput::Continue,
        "and the budget in memory is forgotten too"
    );
}

#[tokio::test]
async fn a_store_that_fails_never_blocks_the_hook() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = plugin_reading(context.clone(), json!({}), noon).await;
    context.break_storage();

    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "a", "ene")).await,
        OnStimulusOutput::Continue,
        "a store that cannot save still lets the stimulus through"
    );
    assert_eq!(
        run_hook(&plugin, stimulus_for(StimulusKind::NodeEvent, "b", "ene")).await,
        OnStimulusOutput::Drop,
        "and the budget in memory counted it"
    );
}

#[tokio::test]
async fn every_pass_through_is_saved_as_settings_class_data() {
    // The stub context asserts the data class on every write: a budget holds no
    // conversation text, so it must not be erased with one.
    let context = StubContext::new("UTC", continue_model());
    let plugin = plugin_reading(context.clone(), json!({}), noon).await;
    run_hook(
        &plugin,
        stimulus_for(StimulusKind::NodeEvent, "the secret window title", "ene"),
    )
    .await;
    let stored = context.stored();
    let record = stored.get("budget/ene").expect("the budget was saved");
    assert_eq!(record["daily_count"], json!(1));
    assert_eq!(record["unanswered"], json!(1));
    assert_eq!(record["day"], json!("2026-01-15"));
    assert!(record.get("last_pass").is_some());
    assert!(
        !record.to_string().contains("window"),
        "no stimulus text reaches the store: {record}"
    );
}

#[tokio::test]
async fn a_quiet_observation_still_costs_a_model_call_with_its_images() {
    let evening = ts("2026-01-15T14:30:00Z");
    let context = StubContext::new("Asia/Tokyo", continue_model());
    let plugin = initialized_plugin(context.clone(), json!({}), evening).await;
    run_hook(
        &plugin,
        stimulus(StimulusKind::PresenceObservation, "a window changed"),
    )
    .await;
    let requests = context.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(request_images(&requests[0]), 1);
}

#[tokio::test]
async fn the_plugin_answers_a_plain_stimulus_with_an_empty_patch() {
    let context = StubContext::new("UTC", continue_model());
    let plugin = initialized_plugin(context, json!({}), noon()).await;
    let mut plain = stimulus(StimulusKind::NodeEvent, "plain");
    plain.blob_ids.clear();
    assert_eq!(run_hook(&plugin, plain).await, OnStimulusOutput::Continue);
}
