//! What the attention layer keeps back: the person's "be quiet", the gesture a
//! hook asks for, and the idle word a companion offers on its own.
//!
//! Every test drives the real kernel and reads the frames a client would see,
//! the requests the model was handed, or the rows the store kept.

#![allow(clippy::expect_used, clippy::unwrap_used)]
#![forbid(unsafe_code)]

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
        id: format!("obs-{}", Timestamp::now().as_millisecond()),
        kind: StimulusKind::PresenceObservation,
        urgency: Urgency::DropIfBusy,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        ..typed("", text)
    }
}

/// One stimulus a device raises about an event of its own, queued for the next
/// turn.
fn queued_event(text: &str) -> Stimulus {
    Stimulus {
        id: format!("event-{}", Timestamp::now().as_millisecond()),
        kind: StimulusKind::NodeEvent,
        urgency: Urgency::Queue,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        ..typed("", text)
    }
}

/// One schedule coming due, as the scheduler raises it.
fn proactive_schedule(text: &str) -> Stimulus {
    let mut metadata = BTreeMap::new();
    metadata.insert("proactive".to_owned(), json!(true));
    Stimulus {
        id: "sched:watering".to_owned(),
        kind: StimulusKind::ScheduleDue,
        urgency: Urgency::Queue,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        metadata,
        ..typed("", text)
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

/// The stimulus patch a hook sends to ask for a gesture with no words.
fn gesture_only() -> StimulusPatch {
    StimulusPatch {
        metadata: BTreeMap::from([("gesture_only".to_owned(), json!(true))]),
        ..StimulusPatch::default()
    }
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
    let mut harness = Harness::start(provider.clone()).await;

    let events = harness.exchange("静かにして").await;
    assert_eq!(
        ending(&events).0,
        ene_protocol::control::TurnPhase::Completed,
        "the turn that asked for silence finished"
    );
    let stored = quiet_until(&harness)
        .await
        .expect("the deadline was saved on the companion's own row");
    let until: Timestamp = stored.parse().expect("an ISO instant");
    let left = until.duration_since(Timestamp::now()).as_secs();
    assert!(
        (2 * 60 * 60 - 60..=2 * 60 * 60 + 60).contains(&left),
        "no deadline means two hours: {left} seconds left"
    );

    // What the host notices on its own no longer arrives.
    let taken = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), observation("窓が開いた"))
        .await
        .expect("the device's news is answered");
    assert!(!taken, "a quiet companion is not woken by an observation");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        harness
            .waiting()
            .iter()
            .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_))),
        "no turn started for the observation"
    );

    // The person's own words still reach it, and answering them cancels nothing.
    let events = harness.exchange("やあ").await;
    assert_eq!(
        ending(&events).0,
        ene_protocol::control::TurnPhase::Completed,
        "a quiet companion still answers the person"
    );
}

#[tokio::test]
async fn a_deadline_that_passed_is_refused_and_says_what_to_send() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "quiet",
            arguments: json!({ "until": "2020-01-01T00:00:00Z" }),
        },
        Step::Text(vec!["その時刻はもう過ぎてるよ"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("21時まで静かにして").await;

    let requests = provider.requests();
    let refused = requests
        .iter()
        .flat_map(|request| tool_results(&request.messages))
        .flat_map(|result| result.content.clone())
        .map(|content| content.to_text("[image]"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        refused.contains("もう過ぎています"),
        "the tool error says the time has passed: {refused}"
    );
    assert!(
        refused.contains("RFC 3339"),
        "the tool error says what to send: {refused}"
    );
    assert_eq!(
        quiet_until(&harness).await,
        None,
        "a refused deadline leaves the companion speaking"
    );
}

#[tokio::test]
async fn a_local_deadline_is_read_on_the_host_clock() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "quiet",
            arguments: json!({ "until": "2030-01-02T09:00" }),
        },
        Step::Text(vec!["9時まで静かにしてるね"]),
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

    harness.exchange("明日の9時まで静かにして").await;

    let stored = quiet_until(&harness).await.expect("the deadline was saved");
    let until: Timestamp = stored.parse().expect("an ISO instant");
    assert_eq!(
        until.to_string(),
        "2030-01-02T00:00:00Z",
        "09:00 in Tokyo is midnight UTC"
    );
}

#[tokio::test]
async fn a_cancel_clears_the_deadline() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "quiet",
            arguments: json!({ "until": "2030-01-02T09:00:00Z" }),
        },
        Step::Text(vec!["静かにしてるね"]),
        Step::Tool {
            name: "quiet",
            arguments: json!({ "cancel": true }),
        },
        Step::Text(vec!["もう話していいよ"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("静かにして").await;
    assert!(quiet_until(&harness).await.is_some(), "a deadline is saved");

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
            .registering_on(&[HookEvent::OnStimulus], false, 100),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), scheduler.clone()]).await;
    harness
        .store
        .set_quiet_until(
            &CompanionId::from(COMPANION),
            Some("2999-01-01T00:00:00Z"),
            &ene_host_kernel::clock::now_iso8601(),
        )
        .await
        .expect("the companion is kept quiet");

    scheduler
        .host()
        .emit_stimulus(proactive_schedule("水やりの時間です"))
        .await
        .expect("the schedule is accepted");

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        harness
            .store
            .list_inbox(&CompanionId::from(COMPANION))
            .await
            .expect("the inbox is readable")
            .is_empty(),
        "a quiet companion's own schedule does not wake a turn"
    );

    // The next turn the person starts carries it as news instead.
    harness.exchange("ねえ").await;
    let requests = provider.requests();
    let last = requests.last().expect("the answer was asked for");
    let said = last
        .messages
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        said.contains("水やりの時間です"),
        "the kept news reached the next turn: {said}"
    );
}

#[tokio::test]
async fn a_gesture_only_turn_shows_expressions_and_no_words() {
    let patch = gesture_only();
    let hook = Arc::new(
        FakePlugin::hook("a.gestures")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![OnStimulusOutput::Mutate { patch }]),
    );
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Text(vec!["[[expr:happy]]こんにちは！"])]),
    );
    let mut harness = Harness::start_with(vec![provider.clone(), hook.clone()]).await;

    let taken = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), queued_event("誰かが来た"))
        .await
        .expect("the event is accepted");
    assert!(taken, "the event was taken up");
    let events = harness.turn_events().await;

    assert_eq!(
        ending(&events).0,
        ene_protocol::control::TurnPhase::Completed,
        "the turn ran to its end"
    );
    assert_eq!(
        delta_text(&events),
        "",
        "a gesture only turn shows no text at all"
    );
    assert!(
        !expressions(&events).is_empty(),
        "the expression the model asked for still goes out"
    );
    assert!(
        messages(&events).is_empty(),
        "nothing was said, so no reply was saved"
    );

    let request = provider.requests();
    let last = request.last().expect("the answer was asked for");
    let asked = last
        .messages
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        asked.contains("仕草だけで応えます"),
        "the model was told what it is showing: {asked}"
    );
}

#[tokio::test]
async fn the_persons_words_are_never_answered_with_a_gesture_alone() {
    let patch = gesture_only();
    let hook = Arc::new(
        FakePlugin::hook("a.gestures")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![OnStimulusOutput::Mutate { patch }]),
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
async fn an_idle_companion_is_offered_a_word() {
    let watcher = Arc::new(FakePlugin::hook("a.perception").registering_on_kinds(
        &[HookEvent::OnStimulus],
        &[StimulusKind::TimeIdle],
        false,
        100,
    ));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), watcher.clone()]).await;
    harness.kernel.set_idle_period(Duration::from_millis(60));

    let events = harness.turn_events().await;
    assert_eq!(
        ending(&events).0,
        ene_protocol::control::TurnPhase::Completed,
        "the idle moment started a turn: {:?}",
        phases(&events)
    );

    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the turns are readable");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].0.cause_kind, "time.idle");
    let said = turns[0].0.cause_text.clone().unwrap_or_default();
    assert!(
        said.contains("何も言葉がありません"),
        "the news says how long it has been quiet: {said}"
    );
    assert_eq!(
        watcher.seen_stimuli.lock().expect("stimuli").len(),
        1,
        "the hook judged the idle moment before it woke a turn"
    );

    // And again while it stays quiet.
    let _second = harness.turn_events().await;
    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the turns are readable");
    assert_eq!(
        turns
            .iter()
            .filter(|(turn, _)| turn.cause_kind == "time.idle")
            .count(),
        2,
        "an idle companion is offered a word every period"
    );
}

#[tokio::test]
async fn an_idle_word_needs_a_hook_that_judges_it() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider).await;
    harness.kernel.set_idle_period(Duration::from_millis(60));

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        harness
            .waiting()
            .iter()
            .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_))),
        "nothing limits how often it would speak, so it does not speak up"
    );
}

#[tokio::test]
async fn a_failing_idle_hook_keeps_the_companion_quiet() {
    let watcher = Arc::new(
        FakePlugin::hook("a.perception")
            .registering_on_kinds(
                &[HookEvent::OnStimulus],
                &[StimulusKind::TimeIdle],
                false,
                100,
            )
            .failing_hooks(),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, watcher.clone()]).await;
    harness.kernel.set_idle_period(Duration::from_millis(60));

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !watcher.seen_stimuli.lock().expect("stimuli").is_empty()
            || watcher.hook_events().contains(&HookEvent::OnStimulus),
        "the hook was asked and did not answer"
    );
    assert!(
        harness
            .waiting()
            .iter()
            .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_))),
        "a hook that cannot answer leaves the idle moment unsaid"
    );
}

#[tokio::test]
async fn a_quiet_companion_is_not_offered_an_idle_word() {
    let watcher = Arc::new(FakePlugin::hook("a.perception").registering_on_kinds(
        &[HookEvent::OnStimulus],
        &[StimulusKind::TimeIdle],
        false,
        100,
    ));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, watcher.clone()]).await;
    harness
        .store
        .set_quiet_until(
            &CompanionId::from(COMPANION),
            Some("2999-01-01T00:00:00Z"),
            &ene_host_kernel::clock::now_iso8601(),
        )
        .await
        .expect("the companion is kept quiet");
    harness.kernel.set_idle_period(Duration::from_millis(60));

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        watcher.seen_stimuli.lock().expect("stimuli").is_empty(),
        "a quiet companion raises no idle moment at all"
    );
    assert!(
        harness
            .waiting()
            .iter()
            .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_))),
        "no turn started"
    );
}

#[tokio::test]
async fn a_refused_idle_hook_answers_a_typed_reason() {
    // The hook is asked and drops every idle moment it is shown: nothing wakes a
    // turn, however often the period comes round.
    let watcher = Arc::new(
        FakePlugin::hook("a.perception")
            .registering_on_kinds(
                &[HookEvent::OnStimulus],
                &[StimulusKind::TimeIdle],
                false,
                100,
            )
            .answering_stimuli(vec![OnStimulusOutput::Drop; 8]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, watcher.clone()]).await;
    harness.kernel.set_idle_period(Duration::from_millis(60));

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !watcher.seen_stimuli.lock().expect("stimuli").is_empty(),
        "the hook was asked"
    );
    assert!(
        harness
            .waiting()
            .iter()
            .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_))),
        "a dropped idle moment starts no turn"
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
    let taken = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), queued_event("誰かが来た"))
        .await
        .expect("the event is accepted");
    assert!(taken);
    harness.turn_events().await;

    let refused = provider
        .requests()
        .iter()
        .flat_map(|request| tool_results(&request.messages))
        .flat_map(|result| result.content.clone())
        .map(|content| content.to_text("[image]"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        refused.contains("利用者本人の発言"),
        "the refusal says why: {refused}"
    );
    assert_eq!(
        quiet_until(&harness).await,
        None,
        "nothing was saved for the person"
    );
}

/// Writes one queued stimulus into the companion's inbox, as a device or a
/// plugin would have left it there.
async fn queue(store: &ene_store::CoreStore, id: &str, stimulus: &Stimulus) {
    store
        .enqueue_inbox_item(
            &ene_store::work::NewInboxItem {
                id: id.to_owned(),
                companion_id: CompanionId::from(COMPANION),
                kind: "stimulus".to_owned(),
                payload_json: serde_json::to_string(stimulus).expect("a stimulus is JSON"),
                ttl_at: None,
            },
            &ene_host_kernel::clock::now_iso8601(),
        )
        .await
        .expect("the row is written");
}

/// Waits until the loop has handled what the harness sent it at startup, so a
/// row written next is read by the turn the test asks for.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(50)).await;
}

/// Nudges the loop to read its inbox, as an enqueue does.
async fn nudge(harness: &Harness) {
    harness
        .kernel
        .call_companion(&ClientId::from(CLIENT), &CompanionId::from(COMPANION))
        .await
        .expect("the loop is nudged");
}

/// Everything one request showed the model, as one string.
fn asked_of(request: &ene_plugin_abi::model::LanguageRequest) -> String {
    request
        .messages
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_turn_that_carries_ordinary_news_beside_a_gesture_still_speaks() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Text(vec!["水やりの時間だよ"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    settle().await;
    // One queued row asks for a gesture, the other is news the person asked to
    // hear: a gesture alone would swallow what matters.
    let mut gesture = queued_event("誰かが来た");
    gesture
        .metadata
        .insert("gesture_only".to_owned(), json!(true));
    queue(&harness.store, "gesture:1", &gesture).await;
    queue(
        &harness.store,
        "report:1",
        &proactive_schedule("水やりの時間です"),
    )
    .await;
    nudge(&harness).await;

    let events = harness.turn_events().await;
    assert_eq!(
        delta_text(&events),
        "水やりの時間だよ",
        "the turn speaks, because not every row it carries was a gesture"
    );
    assert_eq!(messages(&events).len(), 1, "the reply was saved");
    let requests = provider.requests();
    let said = asked_of(requests.last().expect("the answer was asked for"));
    assert!(
        said.contains("誰かが来た") && said.contains("水やりの時間です"),
        "both rows reached the turn: {said}"
    );
}

#[tokio::test]
async fn a_gesture_only_turn_leaves_the_kept_news_for_the_next_one() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    settle().await;
    // A background note the loop keeps, as a proactive schedule kept back by a
    // quiet window would be.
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
    queue(&harness.store, "gesture:2", &gesture).await;
    nudge(&harness).await;
    let events = harness.turn_events().await;
    assert_eq!(delta_text(&events), "", "the gesture turn says nothing");
    let requests = provider.requests();
    let gesture_prompt = asked_of(requests.last().expect("the answer was asked for"));
    assert!(
        !gesture_prompt.contains("窓が開いていたよ"),
        "a turn that says nothing does not use up the kept news: {gesture_prompt}"
    );

    // The next turn that speaks carries it.
    harness.exchange("ねえ").await;
    let requests = provider.requests();
    let next_prompt = asked_of(requests.last().expect("the answer was asked for"));
    assert!(
        next_prompt.contains("窓が開いていたよ"),
        "the kept news reached the next turn that speaks: {next_prompt}"
    );
}

#[tokio::test]
async fn the_hooks_are_told_which_companion_the_stimulus_is_for() {
    let watcher = Arc::new(FakePlugin::hook("a.watch").registering_on_kinds(
        &[HookEvent::OnStimulus],
        &[],
        false,
        100,
    ));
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

    let seen = watcher.seen_stimuli.lock().expect("stimuli").clone();
    let targets = seen
        .iter()
        .map(|stimulus| stimulus.target_companion_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        targets,
        vec![
            Some(CompanionId::from(COMPANION)),
            Some(CompanionId::from(COMPANION))
        ],
        "the hooks are told the companion each stimulus is for"
    );
}

#[tokio::test]
async fn a_slow_idle_hook_holds_up_neither_the_person_nor_a_late_turn() {
    let gates = Gates::new();
    let watcher = Arc::new(
        FakePlugin::hook("a.perception")
            // A hook the host would wait on for half a minute: the loop must
            // not be the one waiting.
            .with_hook_timeout(30_000)
            .registering_on_kinds(
                &[HookEvent::OnStimulus],
                &[StimulusKind::TimeIdle],
                false,
                100,
            ),
    );
    watcher.hold_stimuli(gates.clone());
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, watcher.clone()]).await;
    harness.kernel.set_idle_period(Duration::from_millis(60));

    // The idle hooks are now stuck inside their call.
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the idle chain was asked");
    // No further idle moment is offered, so what comes back below is the answer
    // to a moment that is already over. The loop takes the new period up when
    // the short wait it already started ends.
    harness.kernel.set_idle_period(Duration::from_secs(3_600));
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The person is answered while the hook is still away.
    let answered = tokio::time::timeout(Duration::from_secs(5), harness.exchange("やあ"))
        .await
        .expect("the person's answer does not wait for a plugin hook");
    assert_eq!(
        ending(&answered).0,
        ene_protocol::control::TurnPhase::Completed,
        "the turn answered: {:?}",
        phases(&answered)
    );

    gates.proceed().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        harness
            .waiting()
            .iter()
            .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_))),
        "an idle moment the person already talked over starts no turn"
    );
}

#[tokio::test]
async fn a_quiet_companion_ignores_an_idle_note_from_outside() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider).await;
    harness
        .store
        .set_quiet_until(
            &CompanionId::from(COMPANION),
            Some("2999-01-01T00:00:00Z"),
            &ene_host_kernel::clock::now_iso8601(),
        )
        .await
        .expect("the companion is kept quiet");

    // A device that raises the same kind the loop does is noise, exactly like an
    // observation, while the person asked for silence.
    let idle = Stimulus {
        id: "idle:from-a-device".to_owned(),
        kind: StimulusKind::TimeIdle,
        urgency: Urgency::DropIfBusy,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        ..typed("", "しばらく静かです")
    };
    let taken = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), idle)
        .await
        .expect("the news is answered");
    assert!(!taken, "a quiet companion is not woken by an idle note");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        harness
            .waiting()
            .iter()
            .all(|frame| !matches!(frame.message, ServerControlMessage::TurnState(_))),
        "no turn started for it"
    );
}
