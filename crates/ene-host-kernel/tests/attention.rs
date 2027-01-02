//! What the attention layer keeps back: the person's "be quiet", the gesture a
//! hook asks for, and the idle word a companion offers on its own.

#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on setup failure"
)]

mod support;

use ene_domain::{
    id::{ClientId, CompanionId},
    safety::{Stimulus, StimulusKind, StimulusPatch},
    types::Urgency,
};
use ene_plugin_abi::{descriptor::HookEvent, hooks::OnStimulusOutput};
use ene_protocol::{control::ServerControlMessage, http::PutHostSettingsRequest};
use jiff::Timestamp;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use support::*;

/// One stimulus a device sends about what it saw.
fn observation(text: &str) -> Stimulus {
    Stimulus {
        kind: StimulusKind::PresenceObservation,
        urgency: Urgency::DropIfBusy,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        ..typed("obs-1", text)
    }
}

/// One event a device raises about itself, queued for the next turn.
fn queued_event(text: &str) -> Stimulus {
    Stimulus {
        kind: StimulusKind::NodeEvent,
        urgency: Urgency::Queue,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        ..typed("event-1", text)
    }
}

/// One schedule coming due, as the scheduler raises it.
fn proactive_schedule(text: &str) -> Stimulus {
    Stimulus {
        kind: StimulusKind::ScheduleDue,
        metadata: BTreeMap::from([("proactive".to_owned(), json!(true))]),
        ..queued_event(text)
    }
}

/// The stimulus patch a hook sends to ask for a gesture with no words.
fn gesture_only() -> StimulusPatch {
    StimulusPatch {
        metadata: BTreeMap::from([("gesture_only".to_owned(), json!(true))]),
        ..StimulusPatch::default()
    }
}

/// The deadline stored for the test companion, when it has one.
async fn quiet_until(harness: &Harness) -> Option<String> {
    harness
        .store
        .get_companion(&CompanionId::from(COMPANION))
        .await
        .expect("the companion is readable")
        .expect("the companion exists")
        .quiet_until
}

/// Keeps the companion quiet until `2999`, as an earlier turn asked.
async fn keep_quiet(harness: &Harness) {
    harness
        .store
        .set_quiet_until(
            &CompanionId::from(COMPANION),
            Some("2999-01-01T00:00:00Z"),
            &ene_host_kernel::clock::now_iso8601(),
        )
        .await
        .expect("the companion is kept quiet");
}

/// Whether no turn started in the frames seen so far.
fn no_turn(frames: &[ene_host_kernel::Frame]) -> bool {
    frames
        .iter()
        .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_)))
}

#[tokio::test]
async fn the_person_can_ask_for_silence_and_the_host_stops_speaking_up() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "quiet",
            arguments: json!({}),
        },
        Step::Text(vec!["わかった、静かにしてるね"]),
    ]));
    let mut harness = Harness::start(provider).await;

    let events = harness.exchange("静かにして").await;

    assert_eq!(phase(&events), ene_protocol::control::TurnPhase::Completed);
    let until: Timestamp = quiet_until(&harness)
        .await
        .expect("the deadline was saved on the companion's own row")
        .parse()
        .expect("an ISO instant");
    let left = until.duration_since(Timestamp::now()).as_secs();
    assert!(
        (2 * 60 * 60 - 60..=2 * 60 * 60 + 60).contains(&left),
        "no deadline means two hours: {left} seconds left"
    );

    // What the host notices on its own no longer arrives, whoever raises it.
    let seen = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), observation("窓が開いた"))
        .await
        .expect("the device's news is answered");
    let idle = harness
        .kernel
        .submit_stimulus(
            &ClientId::from(CLIENT),
            Stimulus {
                kind: StimulusKind::TimeIdle,
                urgency: Urgency::DropIfBusy,
                ..typed("idle:from-a-device", "しばらく静かです")
            },
        )
        .await
        .expect("the idle note is answered");
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(!seen, "a quiet companion is not woken by an observation");
    assert!(!idle, "nor by an idle note from outside");
    assert!(no_turn(&harness.waiting()), "no turn started for either");
    // The person's own words still reach it.
    assert_eq!(
        phase(&harness.exchange("やあ").await),
        ene_protocol::control::TurnPhase::Completed,
        "a quiet companion still answers the person"
    );
}

#[tokio::test]
async fn the_quiet_deadline_refuses_the_past_reads_the_host_clock_and_cancels() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "quiet",
            arguments: json!({ "until": "2020-01-01T00:00:00Z" }),
        },
        Step::Text(vec!["その時刻はもう過ぎてるよ"]),
        Step::Tool {
            name: "quiet",
            arguments: json!({ "until": "2030-01-02T09:00" }),
        },
        Step::Text(vec!["9時まで静かにしてるね"]),
        Step::Tool {
            name: "quiet",
            arguments: json!({ "cancel": true }),
        },
        Step::Text(vec!["もう話していいよ"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .put_host_settings(PutHostSettingsRequest {
            timezone: "Asia/Tokyo".to_owned(),
            lan_direct_enabled: false,
            revision: 0,
        })
        .await
        .expect("the host clock is Tokyo");

    harness.exchange("21時まで静かにして").await;
    assert_eq!(
        quiet_until(&harness).await,
        None,
        "a refused deadline leaves the companion speaking"
    );
    let refused = tool_result_text(&provider);
    assert!(refused.contains("もう過ぎています"), "{refused}");
    assert!(
        refused.contains("RFC 3339"),
        "the tool error says what to send: {refused}"
    );

    harness.exchange("明日の9時まで静かにして").await;
    let until: Timestamp = quiet_until(&harness)
        .await
        .expect("the deadline was saved")
        .parse()
        .expect("an ISO instant");
    assert_eq!(
        until.to_string(),
        "2030-01-02T00:00:00Z",
        "09:00 in Tokyo is midnight UTC"
    );

    harness.exchange("もういいよ").await;
    assert_eq!(
        quiet_until(&harness).await,
        None,
        "cancelling takes the deadline away"
    );
}

#[tokio::test]
async fn a_quiet_companion_keeps_a_proactive_schedule_for_the_next_turn() {
    let scheduler = Arc::new(
        FakePlugin::hook("a.scheduler")
            .with_stimulus_sources()
            .hearing(&[HookEvent::OnStimulus]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), scheduler.clone()]).await;
    keep_quiet(&harness).await;

    scheduler
        .host()
        .emit_stimulus(proactive_schedule("水やりの時間です"))
        .await
        .expect("the schedule is accepted");
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(
        no_turn(&harness.waiting()),
        "a quiet companion's own schedule does not wake a turn"
    );
    // The next turn the person starts carries it as news instead.
    harness.exchange("ねえ").await;
    assert!(
        asked(&provider.requests().pop().expect("the answer was asked for"))
            .contains("水やりの時間です"),
        "the kept news reached the next turn"
    );
}

#[tokio::test]
async fn a_gesture_only_turn_shows_expressions_and_no_words() {
    let hook = Arc::new(
        FakePlugin::hook("a.gestures")
            .hearing(&[HookEvent::OnStimulus])
            .answering(Answers::default().stimuli(vec![OnStimulusOutput::Mutate {
                patch: gesture_only(),
            }])),
    );
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Text(vec!["[[expr:happy]]こんにちは！"])]),
    );
    let mut harness = Harness::start_with(vec![provider.clone(), hook]).await;

    let taken = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), queued_event("誰かが来た"))
        .await
        .expect("the event is accepted");
    let events = harness.turn_events().await;

    assert!(taken, "the event was taken up");
    assert_eq!(
        phase(&events),
        ene_protocol::control::TurnPhase::Completed,
        "the turn ran to its end"
    );
    assert_eq!(delta_text(&events), "", "a gesture only turn shows no text");
    assert!(
        !expressions(&events).is_empty(),
        "the expression the model asked for still goes out"
    );
    assert!(
        messages(&events).is_empty(),
        "nothing was said, so nothing was saved"
    );
    assert!(
        asked(&provider.requests().pop().expect("the answer was asked for"))
            .contains("仕草だけで応えます"),
        "the model was told what it is showing"
    );
}

#[tokio::test]
async fn a_gesture_only_turn_keeps_the_news_it_did_not_use() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    // A background note the loop keeps, as a schedule kept back by a quiet window
    // would be.
    let mut kept = observation("窓が開いていたよ");
    kept.urgency = Urgency::Background;
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), kept)
        .await
        .expect("the note is taken");

    let mut gesture = queued_event("誰かが来た");
    gesture
        .metadata
        .insert("gesture_only".to_owned(), json!(true));
    harness
        .store
        .enqueue_inbox_item(
            &ene_store::inbox::NewInboxItem {
                id: "gesture:1".to_owned(),
                companion_id: CompanionId::from(COMPANION),
                kind: "stimulus".to_owned(),
                payload_json: serde_json::to_string(&gesture).expect("a stimulus is JSON"),
                ttl_at: None,
            },
            &ene_host_kernel::clock::now_iso8601(),
        )
        .await
        .expect("the row is written");
    harness
        .kernel
        .call_companion(&ClientId::from(CLIENT), &CompanionId::from(COMPANION))
        .await
        .expect("the loop is nudged");
    let gesture_turn = harness.turn_events().await;

    assert_eq!(
        delta_text(&gesture_turn),
        "",
        "the gesture turn says nothing"
    );
    assert!(
        !asked(&provider.requests().pop().expect("the answer was asked for"))
            .contains("窓が開いていたよ"),
        "a turn that says nothing does not use up the kept news"
    );

    // The next turn that speaks carries it.
    harness.exchange("ねえ").await;
    assert!(
        asked(&provider.requests().pop().expect("the answer was asked for"))
            .contains("窓が開いていたよ"),
        "the kept news reached the next turn that speaks"
    );
}

#[tokio::test]
async fn a_gesture_row_does_not_silence_a_turn_that_carries_news() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["はい"]),
        Step::Text(vec!["水やりの時間だよ"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    // Hold one turn open, so the two rows below wait and reach the next turn
    // together.
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    gates.wait_started().await;
    provider.release(Held::Dialogue);

    // One row asks for a gesture, the other is news the person asked to hear: a
    // gesture alone would swallow what matters.
    let mut gesture = queued_event("誰かが来た");
    gesture
        .metadata
        .insert("gesture_only".to_owned(), json!(true));
    let rows = [
        ("gesture:1", gesture),
        ("report:1", proactive_schedule("水やりの時間です")),
    ];
    for (id, stimulus) in rows {
        harness
            .store
            .enqueue_inbox_item(
                &ene_store::inbox::NewInboxItem {
                    id: id.to_owned(),
                    companion_id: CompanionId::from(COMPANION),
                    kind: "stimulus".to_owned(),
                    payload_json: serde_json::to_string(&stimulus).expect("a stimulus is JSON"),
                    ttl_at: None,
                },
                &ene_host_kernel::clock::now_iso8601(),
            )
            .await
            .expect("the row is written");
    }
    gates.proceed().await;
    assert_eq!(
        delta_text(&harness.turn_events().await),
        "はい",
        "the held turn finishes first"
    );
    let carried = harness.turn_events().await;

    assert_eq!(
        delta_text(&carried),
        "水やりの時間だよ",
        "the turn speaks, because not every row it carries asked for a gesture"
    );
    let said = asked(&provider.requests().pop().expect("the answer was asked for"));
    assert!(
        said.contains("誰かが来た") && said.contains("水やりの時間です"),
        "both rows reached the turn: {said}"
    );
}

#[tokio::test]
async fn an_idle_word_is_offered_only_when_a_hook_judges_it() {
    // Each row: what the loop finds, and whether an idle moment is spoken.
    let dropping = |replies: Vec<OnStimulusOutput>| {
        Arc::new(
            FakePlugin::hook("a.perception")
                .hearing_kinds(&[HookEvent::OnStimulus], &[StimulusKind::TimeIdle])
                .answering(Answers::default().stimuli(replies)),
        )
    };
    let failing = Arc::new(
        FakePlugin::hook("a.perception")
            .hearing_kinds(&[HookEvent::OnStimulus], &[StimulusKind::TimeIdle])
            .answering(Answers::default().all_failing()),
    );
    let cases: Vec<(&str, Option<Arc<FakePlugin>>, bool)> = vec![
        (
            "a hook that drops every idle moment",
            Some(dropping(vec![OnStimulusOutput::Drop; 8])),
            true,
        ),
        ("a hook that fails", Some(failing), true),
        ("no hook at all", None, false),
        ("a quiet companion", Some(dropping(Vec::new())), false),
    ];
    for (case, watcher, asked) in cases {
        let provider = Arc::new(FakePlugin::provider("fake", "fake"));
        let mut plugins = vec![provider];
        if let Some(watcher) = &watcher {
            plugins.push(watcher.clone());
        }
        let mut harness = Harness::start_with(plugins).await;
        if case == "a quiet companion" {
            keep_quiet(&harness).await;
        }
        harness.kernel.set_idle_period(Duration::from_millis(60));
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(no_turn(&harness.waiting()), "{case}: no turn woke");
        if let Some(watcher) = &watcher {
            assert_eq!(
                !watcher.hooks().is_empty(),
                asked,
                "{case}: whether the idle hook was asked at all"
            );
        }
    }
}

#[tokio::test]
async fn a_slow_idle_hook_holds_up_neither_the_person_nor_a_late_turn() {
    let gates = Gates::new();
    let watcher = Arc::new(
        FakePlugin::hook("a.perception")
            // A hook the host would wait on for half a minute: the loop must not
            // be the one waiting.
            .hearing_kinds(&[HookEvent::OnStimulus], &[StimulusKind::TimeIdle])
            .timeout(30_000),
    );
    watcher.hold(Held::Stimulus, &gates);
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, watcher.clone()]).await;
    harness.kernel.set_idle_period(Duration::from_millis(60));

    gates.wait_started().await;
    // No further idle moment is offered, so what comes back is the answer to a
    // moment that is already over.
    harness.kernel.set_idle_period(Duration::from_secs(3_600));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let answered = tokio::time::timeout(Duration::from_secs(5), harness.exchange("やあ")).await;

    assert_eq!(
        phase(&answered.expect("the person's answer does not wait for a plugin hook")),
        ene_protocol::control::TurnPhase::Completed
    );
    gates.proceed().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        no_turn(&harness.waiting()),
        "an idle moment the person already talked over starts no turn"
    );
}

#[tokio::test]
async fn an_idle_companion_is_offered_a_word_every_period() {
    let watcher = Arc::new(
        FakePlugin::hook("a.perception")
            .hearing_kinds(&[HookEvent::OnStimulus], &[StimulusKind::TimeIdle]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, watcher.clone()]).await;
    harness.kernel.set_idle_period(Duration::from_millis(60));

    let events = harness.turn_events().await;

    assert_eq!(
        phase(&events),
        ene_protocol::control::TurnPhase::Completed,
        "the idle moment started a turn: {:?}",
        phases(&events)
    );
    let turns = harness.turns().await;
    assert_eq!(turns[0].0.cause_kind, "time.idle");
    assert!(
        turns[0]
            .0
            .cause_text
            .clone()
            .unwrap_or_default()
            .contains("何も言葉がありません"),
        "the news says how long it has been quiet"
    );
    assert_eq!(
        watcher.stimuli().len(),
        1,
        "the hook judged the idle moment before it woke a turn"
    );

    harness.turn_events().await;
    assert_eq!(
        harness
            .turns()
            .await
            .iter()
            .filter(|(turn, _)| turn.cause_kind == "time.idle")
            .count(),
        2,
        "an idle companion is offered a word every period"
    );
}

#[tokio::test]
async fn a_setting_turn_cannot_quiet_the_companion() {
    // Only a turn that answers the person's own words may ask for silence: a
    // news turn is refused with a typed reason, not by quietly saving nothing.
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "quiet",
            arguments: json!({}),
        },
        Step::Text(vec!["まだ静かにできる立場じゃないみたい"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), queued_event("誰かが来た"))
        .await
        .expect("the event is accepted");

    harness.turn_events().await;

    assert!(
        tool_result_text(&provider).contains("利用者本人の発言"),
        "the refusal says why"
    );
    assert_eq!(
        quiet_until(&harness).await,
        None,
        "nothing was saved for the person"
    );
}

#[tokio::test]
async fn a_person_answering_a_gesture_ask_still_gets_words() {
    let hook = Arc::new(
        FakePlugin::hook("a.gestures")
            .hearing(&[HookEvent::OnStimulus])
            .answering(Answers::default().stimuli(vec![OnStimulusOutput::Mutate {
                patch: gesture_only(),
            }])),
    );
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["やあ！"])]),
    );
    let mut harness = Harness::start_with(vec![provider, hook]).await;

    let events = harness.exchange("やあ").await;

    assert_eq!(
        delta_text(&events),
        "やあ！",
        "a hook may not turn the person's own words into a gesture"
    );
    assert_eq!(messages(&events).len(), 1, "the reply was saved as usual");
}

#[tokio::test]
async fn the_hooks_are_told_which_companion_the_stimulus_is_for() {
    let watcher = Arc::new(FakePlugin::hook("a.watch").hearing(&[HookEvent::OnStimulus]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, watcher.clone()]).await;

    // A device that names no companion: the attention layer picks the one the
    // person is with, and the hooks must read that one.
    let mut news = observation("窓が開いた");
    news.target_companion_id = None;
    let taken = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), news)
        .await
        .expect("the news is answered");
    assert!(taken);
    harness.turn_events().await;
    // The person's own words too, so their reply resets the right count.
    harness.exchange("やあ").await;

    let targets: Vec<Option<CompanionId>> = watcher
        .stimuli()
        .iter()
        .map(|stimulus| stimulus.target_companion_id.clone())
        .collect();
    assert_eq!(
        targets,
        vec![Some(CompanionId::from(COMPANION)); 2],
        "the hooks are told the companion each stimulus is for"
    );
}
