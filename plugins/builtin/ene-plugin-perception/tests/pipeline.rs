//! Every behaviour of the perception plugin through its `Extension` hook: the
//! kinds it screens, masking and blocked apps, the dedup gate, the frequency
//! rules and quiet hours, the triage model and the budget it saves.

mod support;

use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusKind;
use ene_domain::types::ModelPriority;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::OnStimulusOutput::{Continue, Drop};
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, OnStimulusInput};
use ene_plugin_abi::host::Extension;
use ene_plugin_abi::model::Effort;
use serde_json::json;
use support::*;

#[tokio::test]
async fn only_the_screened_kinds_are_screened() {
    // An observation, a node event and idle time take the whole pipeline, so a
    // frequency of `off` keeps them from the head.
    for kind in [
        StimulusKind::PresenceObservation,
        StimulusKind::NodeEvent,
        StimulusKind::TimeIdle,
    ] {
        let screen = Screen::noon(json!({"frequency": "off"})).await;
        let output = screen.run(stimulus(kind, "a window changed")).await;
        assert_eq!(output, Drop, "{kind:?} is screened");
    }

    // The person's own words and touch, and every kind this plugin does not
    // handle, pass untouched: no masking, no blocked app, no frequency limit.
    let settings = json!({"frequency": "off", "blocked_apps": [{"name": "chrome"}]});
    for kind in [
        StimulusKind::UserText,
        StimulusKind::PresenceTouch,
        StimulusKind::PresenceReturned,
        StimulusKind::ScheduleDue,
        StimulusKind::PluginEvent,
    ] {
        let screen = Screen::noon(settings.clone()).await;
        let mut untouched = stimulus(kind, "password=hunter2 in chrome");
        untouched.metadata.insert("app".to_owned(), json!("chrome"));
        assert_eq!(screen.run(untouched).await, Continue, "{kind:?}");
        assert_eq!(screen.host.model_calls(), 0, "{kind:?} is not read");
    }
}

#[tokio::test]
async fn every_built_in_secret_shape_is_masked_before_anything_reads_the_text() {
    let cases = [
        ("Bearer abc.def-123", "abc.def-123"),
        ("key sk-abcdefgh1234", "sk-abcdefgh1234"),
        ("token ghp_abcdefghijklmnopqrst", "ghp_abcdefghijklmnopqrst"),
        (
            "x github_pat_abcdefghijklmnopqrst",
            "github_pat_abcdefghijklmnopqrst",
        ),
        ("key AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
        ("password=hunter2", "hunter2"),
        ("secret: s3cr3t", "s3cr3t"),
        ("api_key=abcd1234", "abcd1234"),
        ("card 4111 1111 1111 1111", "4111 1111 1111 1111"),
        ("card 4111111111111111", "4111111111111111"),
        // A Japanese character before the key is still a boundary.
        ("パスワードにpassword=hunter2", "hunter2"),
        ("秘密の token=abc123", "abc123"),
    ];
    for (text, secret) in cases {
        let screen = Screen::noon(json!({})).await;
        let observation = stimulus(StimulusKind::PresenceObservation, text);
        let masked = patched(screen.run(observation).await);
        let masked = masked.text.expect("masked text");
        assert!(!masked.contains(secret), "{text} -> {masked}");
        assert!(masked.contains("[REDACTED]"), "{text} -> {masked}");
        let asked = request_text(&screen.host.requests()[0]);
        assert!(!asked.contains(secret), "the model saw {text}: {asked}");
    }

    // Nothing secret: no patch at all, and an ASCII word is not a key.
    let clean = Screen::noon(json!({})).await;
    assert_eq!(clean.event("mypassword=notmatched").await, Continue);
}

#[tokio::test]
async fn a_user_pattern_adds_to_the_rules_and_an_invalid_one_is_skipped() {
    let rows = json!([{"pattern": "secret-\\d+"}, {"name": "none"}, {"pattern": "("}]);
    let screen = Screen::noon(json!({"masked_patterns": rows})).await;
    let masked = patched(screen.event("my secret-123 and sk-abcdefgh1234").await);
    let masked = masked.text.expect("masked text");
    assert!(!masked.contains("secret-123"), "{masked}");
    assert!(
        !masked.contains("sk-abcdefgh1234"),
        "a bad user pattern leaves the built-in rules alone: {masked}"
    );
}

#[tokio::test]
async fn a_blocked_app_is_compared_against_the_app_metadata_alone() {
    let settings = json!({"blocked_apps": [{"name": "chrome"}, {"name": "  "}]});
    // Trimmed, case-insensitive and with or without `.exe`.
    for app in ["Chrome", "CHROME", " chrome.exe "] {
        let screen = Screen::noon(settings.clone()).await;
        let mut observation = stimulus(StimulusKind::PresenceObservation, "a title");
        observation.metadata.insert("app".to_owned(), json!(app));
        assert_eq!(screen.run(observation).await, Drop, "{app} is the app");
    }
    // No substring: another name is another app, and with `app` present the text
    // is not searched at all.
    for app in ["google chrome", "chromebook", "Terminal"] {
        let screen = Screen::noon(settings.clone()).await;
        let mut observation = stimulus(StimulusKind::PresenceObservation, "chrome");
        observation.metadata.insert("app".to_owned(), json!(app));
        assert_eq!(screen.run(observation).await, Continue, "{app}");
    }
}

#[tokio::test]
async fn a_blocked_app_without_app_metadata_is_a_whole_word_of_the_text() {
    let settings = json!({"blocked_apps": [{"name": "LINE"}]});
    // A name next to Japanese characters is still that name.
    for text in ["LINEを開いた", "in LINE today", "LINE"] {
        let screen = Screen::noon(settings.clone()).await;
        assert_eq!(screen.event(text).await, Drop, "{text} names it");
    }
    // A longer word is not the app, wherever it stands.
    for text in ["the deadline is close", "online shopping", "an outline"] {
        let screen = Screen::noon(settings.clone()).await;
        assert_eq!(screen.event(text).await, Continue, "{text} does not");
    }
}

#[tokio::test]
async fn each_tier_sets_the_interval_between_stimuli() {
    for (tier, minutes) in [("low", 180), ("normal", 60), ("high", 20)] {
        let screen = Screen::noon(json!({"frequency": tier})).await;
        screen.answer(ANSWER_CONTINUE);
        assert_eq!(screen.event("a").await, Continue, "{tier} speaks at once");
        screen.run(words()).await;
        screen.advance(minutes * 60 - 1);
        let early = screen.event("b").await;
        assert_eq!(early, Drop, "{tier} waits {minutes}m");
        screen.advance(1);
        screen.answer(ANSWER_CONTINUE);
        assert_eq!(screen.event("c").await, Continue, "{tier} is due");
    }
}

#[tokio::test]
async fn each_tier_caps_its_local_day() {
    for (tier, cap) in [("low", 3), ("normal", 8), ("high", 20)] {
        // A one-minute interval keeps the loop short; the cap is the tier's.
        let settings = json!({"frequency": tier, "min_interval_minutes": 1});
        let screen = Screen::noon(settings).await;
        for pass in 1..=cap {
            screen.answer(ANSWER_CONTINUE);
            let output = screen.event(&format!("event {pass}")).await;
            assert_eq!(output, Continue, "{tier} pass {pass} of {cap}");
            screen.run(words()).await;
            screen.advance(60);
        }
        let extra = screen.event("one more").await;
        assert_eq!(extra, Drop, "{tier} stops at {cap} a day");
    }
}

#[tokio::test]
async fn a_row_overrides_the_interval_and_the_daily_count() {
    let settings = json!({"companions": [
        {"companion_id": "ene", "min_interval_minutes": 5, "daily_limit": 2}
    ]});
    let screen = Screen::noon(settings).await;
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("a").await, Continue);
    // The streak starts over, so only the row's own five minutes apply.
    screen.run(words()).await;
    screen.advance(5 * 60);
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("b").await, Continue, "five minutes");
    screen.run(words()).await;
    screen.advance(5 * 60);
    assert_eq!(screen.event("c").await, Drop, "its two a day");
}

#[tokio::test]
async fn one_companions_row_and_budget_never_apply_to_another() {
    // The numbers cannot revive a tier that asks for no stimulus at all.
    let row = json!({"companion_id": "ene", "frequency": "off",
        "min_interval_minutes": 1, "daily_limit": 5});
    let screen = Screen::noon(json!({"companions": [row]})).await;
    let event = |companion: &str| for_companion(StimulusKind::NodeEvent, "a", companion);
    assert_eq!(screen.run(event("ene")).await, Drop, "ene's row is off");
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.run(event("mio")).await, Continue, "mio keeps it");
    assert_eq!(screen.run(event("mio")).await, Drop, "and spent its hour");
}

#[tokio::test]
async fn a_daily_limit_of_zero_lets_nothing_through() {
    let settings = json!({"companions": [{"companion_id": "ene", "daily_limit": 0}]});
    let screen = Screen::noon(settings).await;
    assert_eq!(
        screen.event("a").await,
        Drop,
        "zero a day is what was asked"
    );
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.run(node_event("mio", "a")).await, Continue);
}

#[tokio::test]
async fn invalid_settings_are_ignored_and_the_tier_stays() {
    let settings = json!({
        "frequency": "lots",
        "min_interval_minutes": 0,
        "daily_limit": -1,
        "quiet_hours_start": 25,
        "quiet_hours_end": -1,
        "companions": [{
            "companion_id": "ene",
            "frequency": "lots",
            "min_interval_minutes": 0,
            "daily_limit": -1,
            "quiet_hours_start": 25,
            "quiet_hours_end": -1
        }]
    });
    let screen = Screen::noon(settings).await;
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("a").await, Continue);
    screen.run(words()).await;
    screen.advance(59 * 60);
    assert_eq!(screen.event("b").await, Drop, "the hour still holds");
    screen.advance(60);
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("c").await, Continue, "and it is all there is");
}

#[tokio::test]
async fn each_unanswered_pass_doubles_the_interval_and_the_person_sets_it_back() {
    let screen = Screen::noon(json!({})).await;
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("a").await, Continue);
    screen.advance(61 * 60);
    assert_eq!(screen.event("b").await, Drop, "the second waits two hours");
    screen.advance(60 * 60);
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("c").await, Continue, "two hours on");
    // The person answers, so the hour is back instead of four.
    screen.run(words()).await;
    screen.advance(60 * 60);
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(
        screen.event("d").await,
        Continue,
        "one hour after the words"
    );
}

#[tokio::test]
async fn a_touch_without_a_target_sets_every_streak_back() {
    let screen = Screen::noon(json!({})).await;
    for companion in ["ene", "mio"] {
        screen.answer(ANSWER_CONTINUE);
        let spoken = screen.run(for_companion(StimulusKind::NodeEvent, "a", companion));
        assert_eq!(spoken.await, Continue, "{companion} speaks first");
    }
    screen.advance(61 * 60);
    let mut touch = for_companion(StimulusKind::PresenceTouch, "", "ene");
    touch.target_companion_id = None;
    assert_eq!(screen.run(touch).await, Continue);
    for companion in ["ene", "mio"] {
        screen.answer(ANSWER_CONTINUE);
        let spoken = screen.run(for_companion(StimulusKind::NodeEvent, "b", companion));
        assert_eq!(spoken.await, Continue, "{companion} speaks again");
    }
}

#[tokio::test]
async fn a_full_daily_cap_waits_for_the_next_local_date() {
    let settings = json!({"daily_limit": 1, "min_interval_minutes": 1});
    let screen = Screen::noon(settings).await;
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("a").await, Continue);
    screen.run(words()).await;
    screen.advance(60 * 60);
    assert_eq!(screen.event("b").await, Drop, "one pass is this day");
    screen.advance(24 * 60 * 60);
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("c").await, Continue, "the next date resets it");
}

#[tokio::test]
async fn a_quiet_hour_travels_as_a_gesture_that_still_counts() {
    // 23:30 in Tokyo: inside the default 23..7 quiet window.
    let evening = instant("2026-01-15T14:30:00Z");
    let screen = Screen::at(json!({}), "Asia/Tokyo", evening).await;
    screen.answer(ANSWER_CONTINUE);
    let changed = stimulus(StimulusKind::PresenceObservation, "a window changed");
    let patch = patched(screen.run(changed).await);
    assert_eq!(patch.metadata.get("gesture_only"), Some(&json!(true)));
    assert_eq!(patch.urgency_downgrade, None, "the urgency is unchanged");
    assert_eq!(screen.host.model_calls(), 1, "it is triaged as usual");

    // 00:30 in Tokyo: the same quiet night and the same budget, so the gesture
    // spent the interval.
    screen.advance(60 * 60);
    let later = stimulus(StimulusKind::PresenceObservation, "another window");
    assert_eq!(screen.run(later).await, Drop, "the gesture spent it");

    // `time.idle` only asks for speech, which the quiet hour forbids.
    let idle = Screen::at(json!({}), "Asia/Tokyo", evening).await;
    idle.answer(ANSWER_CONTINUE);
    assert_eq!(idle.run(stimulus(StimulusKind::TimeIdle, "")).await, Drop);
    assert_eq!(idle.host.model_calls(), 0, "the model was never asked");

    // The same instant is ordinary hours in UTC: the window follows the host zone.
    let utc = Screen::at(json!({}), "UTC", evening).await;
    utc.answer(ANSWER_CONTINUE);
    let spoken = utc.run(stimulus(StimulusKind::TimeIdle, "")).await;
    assert_eq!(spoken, Continue, "this instant is not quiet in UTC");

    // A window that starts and ends at the same hour is no window at all.
    let open = json!({"quiet_hours_start": 0, "quiet_hours_end": 0});
    let open = Screen::at(open, "Asia/Tokyo", evening).await;
    open.answer(ANSWER_CONTINUE);
    let spoken = open.run(stimulus(StimulusKind::TimeIdle, "")).await;
    assert_eq!(spoken, Continue, "no window at all");

    // A window inside one day covers only its own hours: 03:00 JST is quiet in
    // 1..5 and 00:00 JST is not.
    let night = json!({"quiet_hours_start": 1, "quiet_hours_end": 5});
    let early = Screen::at(night.clone(), "Asia/Tokyo", instant("2026-01-15T18:00:00Z")).await;
    early.answer(ANSWER_CONTINUE);
    assert_eq!(early.run(stimulus(StimulusKind::TimeIdle, "")).await, Drop);
    let late = Screen::at(night, "Asia/Tokyo", evening).await;
    late.answer(ANSWER_CONTINUE);
    assert_eq!(
        late.run(stimulus(StimulusKind::TimeIdle, "")).await,
        Continue
    );

    // A row's own window replaces the host-wide one, so `ene` may speak.
    let own = json!({"companions": [{"companion_id": "ene",
        "quiet_hours_start": 0, "quiet_hours_end": 0}]});
    let own = Screen::at(own, "Asia/Tokyo", evening).await;
    own.answer(ANSWER_CONTINUE);
    let spoken = own.run(stimulus(StimulusKind::TimeIdle, "")).await;
    assert_eq!(spoken, Continue, "the row's own window wins");

    // A local-only sighting in a quiet hour: only the summary travels, as a
    // gesture, and the raw images stay behind.
    let private = Screen::at(json!({}), "Asia/Tokyo", evening).await;
    private.answer(ANSWER_SUMMARY);
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw text");
    local.local_only = true;
    let patch = patched(private.run(local).await);
    assert_eq!(patch.text.as_deref(), Some("brief gist"));
    assert!(patch.drop_blobs);
    assert_eq!(patch.metadata.get("gesture_only"), Some(&json!(true)));
}

#[tokio::test]
async fn an_identical_repeat_is_dropped_without_a_model_call() {
    let screen = Screen::noon(json!({})).await;
    screen.answer(ANSWER_DROP);
    assert_eq!(screen.event("noise").await, Drop);
    screen.advance(5 * 60);
    assert_eq!(screen.event("noise").await, Drop, "a repeat in ten minutes");
    assert_eq!(screen.host.model_calls(), 1, "and no model call");
    screen.advance(6 * 60);
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("noise").await, Continue, "past the window");
    assert_eq!(screen.host.model_calls(), 2);
}

#[tokio::test]
async fn two_concurrent_stimuli_spend_one_budget() {
    let screen = Screen::noon(json!({})).await;
    screen.answer(ANSWER_CONTINUE);
    screen.answer(ANSWER_CONTINUE);
    let (first, second) = tokio::join!(screen.event("first"), screen.event("second"));
    let passed = [first, second].iter().filter(|o| **o == Continue).count();
    assert_eq!(passed, 1, "one instant and one budget: only one passes");
    assert_eq!(screen.host.model_calls(), 2, "both were triaged first");
}

#[tokio::test]
async fn the_triage_answer_decides_the_stimulus() {
    let cases = [
        (ANSWER_CONTINUE, Continue),
        (ANSWER_DROP, Drop),
        // Nonsense, or an action the schema does not name, is the advisory
        // fallback: the stimulus travels on.
        ("not json at all", Continue),
        (r#"{"action":"explode"}"#, Continue),
        ("```json\n{\"action\":\"drop\"}\n```", Drop),
    ];
    for (reply, expected) in cases {
        let screen = Screen::noon(json!({})).await;
        screen.answer(reply);
        assert_eq!(screen.event("a window changed").await, expected, "{reply}");
    }
}

#[tokio::test]
async fn a_model_that_fails_passes_the_masking_patch_on() {
    let screen = Screen::noon(json!({})).await;
    screen.host.queue_failure("unassigned slot");
    let masked = patched(screen.event("key sk-abcdefgh1234 leaked").await);
    let masked = masked.text.expect("masked text");
    assert!(!masked.contains("sk-abcdefgh1234"), "{masked}");
    assert!(masked.contains("[REDACTED]"), "{masked}");
}

#[tokio::test]
async fn triage_turned_off_never_calls_the_model() {
    let screen = Screen::noon(json!({"triage_enabled": false})).await;
    screen.answer(ANSWER_DROP);
    assert_eq!(screen.event("a window changed").await, Continue);
    assert_eq!(screen.host.model_calls(), 0, "no model decides");
}

#[tokio::test]
async fn time_idle_is_never_triaged() {
    let screen = Screen::noon(json!({})).await;
    screen.answer(ANSWER_DROP);
    assert_eq!(
        screen.run(stimulus(StimulusKind::TimeIdle, "")).await,
        Continue
    );
    assert_eq!(screen.host.model_calls(), 0, "only sightings and events");
}

#[tokio::test]
async fn a_summary_replaces_the_text_and_keeps_the_images_unless_local_only() {
    let screen = Screen::noon(json!({})).await;
    screen.answer(ANSWER_SUMMARY);
    let raw = stimulus(StimulusKind::PresenceObservation, "raw text");
    let patch = patched(screen.run(raw).await);
    assert_eq!(patch.text.as_deref(), Some("brief gist"));
    assert!(!patch.drop_blobs, "the images travel on");

    let local = Screen::noon(json!({})).await;
    local.answer(ANSWER_SUMMARY);
    let mut raw = stimulus(StimulusKind::PresenceObservation, "raw text");
    raw.local_only = true;
    let patch = patched(local.run(raw).await);
    assert_eq!(patch.text.as_deref(), Some("brief gist"));
    assert!(patch.drop_blobs, "a local-only screen stops travelling");
    assert!(local.host.requests()[0].local_only);
}

#[tokio::test]
async fn a_local_only_stimulus_needs_a_summary_to_travel() {
    let replies = [ANSWER_CONTINUE, "not json at all", r#"{"action":"x"}"#];
    for reply in replies {
        let screen = Screen::noon(json!({})).await;
        screen.answer(reply);
        let mut local = stimulus(StimulusKind::PresenceObservation, "raw text");
        local.local_only = true;
        assert_eq!(screen.run(local).await, Drop, "{reply} cannot vouch");
    }
    // No model assigned, triage turned off and a kind no triage sees: none of
    // them has a summary to travel as either.
    for (settings, kind) in [
        (json!({}), StimulusKind::PresenceObservation),
        (
            json!({"triage_enabled": false}),
            StimulusKind::PresenceObservation,
        ),
        (json!({}), StimulusKind::TimeIdle),
    ] {
        let screen = Screen::noon(settings).await;
        let mut local = stimulus(kind, "raw text");
        local.local_only = true;
        assert_eq!(screen.run(local).await, Drop, "{kind:?} has none");
    }
}

#[tokio::test]
async fn a_silent_triage_model_drops_a_local_only_screen_when_the_bound_runs_out() {
    let screen = Screen::noon(json!({})).await;
    screen.host.queue_silence();
    let mut local = stimulus(StimulusKind::PresenceObservation, "raw text");
    local.local_only = true;
    assert_eq!(screen.run(local).await, Drop);
    assert_eq!(screen.host.model_calls(), 1, "triage was asked once");
}

#[tokio::test]
async fn the_triage_request_names_the_slot_the_companion_and_the_images() {
    let screen = Screen::noon(json!({})).await;
    screen.answer(ANSWER_CONTINUE);
    let observation = stimulus(StimulusKind::PresenceObservation, "screen text");
    screen.run(observation).await;

    let request = &screen.host.requests()[0];
    assert_eq!(request.model, "attention.triage");
    assert_eq!(request.companion_id, Some(CompanionId::from("ene")));
    assert_eq!(request.priority, ModelPriority::Background);
    assert_eq!(request.reasoning, Some(Effort::Low));
    assert!(
        !request.local_only,
        "an ordinary sighting may leave the host"
    );
    assert_eq!(request_text(request), "screen text");
    assert_eq!(images(request), 1);
    assert!(
        request.output_schema.is_some(),
        "the answer is schema-bound"
    );
}

#[tokio::test]
async fn a_call_that_fails_with_images_is_retried_once_without_them() {
    let screen = Screen::noon(json!({})).await;
    screen.host.queue_failure("this model cannot read images");
    screen.answer(ANSWER_CONTINUE);
    let observation = stimulus(StimulusKind::PresenceObservation, "screen text");
    assert_eq!(screen.run(observation).await, Continue);
    let requests = screen.host.requests();
    assert_eq!(requests.len(), 2, "one retry, and only one");
    assert_eq!(images(&requests[0]), 1);
    assert_eq!(images(&requests[1]), 0, "the retry asks about the text");

    // A stimulus with no image has nothing to leave out.
    let plain = Screen::noon(json!({})).await;
    plain.host.queue_failure("unassigned slot");
    assert_eq!(plain.run(node_event("ene", "text")).await, Continue);
    assert_eq!(plain.host.model_calls(), 1);
}

#[tokio::test]
async fn a_restart_keeps_the_interval_the_daily_count_and_the_settings_class() {
    let settings = json!({"min_interval_minutes": 5, "daily_limit": 1});
    let screen = Screen::noon(settings.clone()).await;
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("the window title").await, Continue);
    screen.advance(10 * 60);

    let record = screen.host.get("budget/ene").expect("the budget was saved");
    let class = screen.host.class("budget/ene");
    assert_eq!(class, Some(DataClass::Settings), "settings-class data");
    assert_eq!(record["daily_count"], json!(1));
    assert_eq!(record["unanswered"], json!(1));
    assert_eq!(record["day"], json!("2026-01-15"));
    assert!(
        !record.to_string().contains("window"),
        "no stimulus text reaches the store: {record}"
    );

    let restarted = screen.restarted(settings).await;
    assert_eq!(
        restarted.event("another title").await,
        Drop,
        "the pass survived"
    );
}

#[tokio::test]
async fn a_saved_budget_that_no_longer_decodes_is_skipped() {
    let host = host("UTC");
    host.seed("budget/ene", json!("not a budget"));
    host.seed("budget/mio", json!({"last_pass": "soon"}));
    host.seed("something-else", json!({"last_pass": 1}));
    let now = clock(instant(NOON));
    let plugin = initialized(&host, json!({}), reading(now.clone())).await;

    for companion in ["ene", "mio"] {
        host.queue_reply(ANSWER_CONTINUE);
        let stimulus = for_companion(StimulusKind::NodeEvent, "a", companion);
        let output = plugin.on_stimulus(OnStimulusInput { stimulus }).await;
        assert_eq!(output.ok(), Some(Continue), "{companion} starts over");
    }
}

#[tokio::test]
async fn a_clock_set_back_does_not_silence_a_companion() {
    let host = host("UTC");
    // A pass saved in the future: the host clock moved back since it was written.
    host.seed("budget/ene", json!({"last_pass": 4_102_444_800_i64}));
    let now = clock(instant(NOON));
    let plugin = initialized(&host, json!({}), reading(now.clone())).await;
    host.queue_reply(ANSWER_CONTINUE);
    let stimulus = node_event("ene", "a window changed");
    let output = plugin.on_stimulus(OnStimulusInput { stimulus }).await;
    assert_eq!(output.ok(), Some(Continue), "it is not silenced");
}

#[tokio::test]
async fn deleting_a_companion_forgets_its_budget() {
    let screen = Screen::noon(json!({})).await;
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("a").await, Continue);
    assert!(screen.host.get("budget/ene").is_some());

    screen
        .plugin
        .on_companion_deleted(OnCompanionDeletedInput {
            companion_id: CompanionId::from("ene"),
        })
        .await
        .expect("the deletion hook answers");
    assert!(
        screen.host.get("budget/ene").is_none(),
        "the saved budget goes with the companion"
    );
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("b").await, Continue, "and so does the memory");
}

#[tokio::test]
async fn a_store_that_fails_never_lets_more_through() {
    let screen = Screen::noon(json!({})).await;
    screen.host.break_storage();
    screen.answer(ANSWER_CONTINUE);
    assert_eq!(screen.event("a").await, Continue, "it still travels");
    assert_eq!(screen.event("b").await, Drop, "and was counted in memory");
}
