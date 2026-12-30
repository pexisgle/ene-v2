//! The resident loop: one turn at a time per companion, the four urgencies, the
//! SQLite inbox, moving a companion and stopping or erasing a running turn.
//!
//! Every race here is staged with the provider's gates, never with a sleep.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use ene_domain::{
    id::{ClientId, CompanionId, TurnId},
    safety::{Attachment, Stimulus, StimulusKind, StimulusPatch},
    types::{ErrorReason, SpeakerKind, Urgency},
};
use ene_host_kernel::{Frame, Kernel};
use ene_plugin_abi::{descriptor::HookEvent, hooks::OnStimulusOutput};
use ene_protocol::control::{ServerControlMessage, TurnPhase};
use ene_store::credentials::SecretStore;
use std::{collections::BTreeMap, sync::Arc};
use support::*;

/// One stimulus of the kind and urgency under test.
fn stimulus(kind: StimulusKind, urgency: Urgency, id: &str, text: &str) -> Stimulus {
    Stimulus {
        expires_at: None,
        id: id.to_owned(),
        kind,
        urgency,
        source_client_id: Some(ClientId::from(CLIENT)),
        target_companion_id: None,
        text: Some(text.to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: BTreeMap::new(),
    }
}

/// Sends one stimulus as the person's device, answering whether a companion
/// took it up.
async fn submit(harness: &Harness, stimulus: Stimulus) -> bool {
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), stimulus)
        .await
        .expect("the stimulus is accepted")
}

/// The companion one test talks to.
fn companion_id() -> CompanionId {
    CompanionId::from(COMPANION)
}

/// Where one frame of a turn sits in the stream, whatever its phase.
fn mentions(frame: &Frame, turn_id: &TurnId) -> bool {
    match &frame.message {
        ServerControlMessage::TurnState(state) => &state.turn_id == turn_id,
        ServerControlMessage::TurnDelta(delta) => &delta.turn_id == turn_id,
        ServerControlMessage::TurnExpression(expression) => &expression.turn_id == turn_id,
        _ => false,
    }
}

/// The first frame of one turn.
fn first_of(frames: &[Frame], turn_id: &TurnId) -> usize {
    frames
        .iter()
        .position(|frame| mentions(frame, turn_id))
        .expect("the turn is in the stream")
}

/// Where one turn reached a phase.
fn phase_at(frames: &[Frame], turn_id: &TurnId, phase: TurnPhase) -> usize {
    frames
        .iter()
        .position(|frame| match &frame.message {
            ServerControlMessage::TurnState(state) => {
                &state.turn_id == turn_id && state.phase == phase
            }
            _ => false,
        })
        .unwrap_or_else(|| panic!("{turn_id} never reached {phase:?}"))
}

/// The turn the stream shows reaching one phase.
fn turn_ending(frames: &[Frame], phase: TurnPhase) -> TurnId {
    frames
        .iter()
        .find_map(|frame| match &frame.message {
            ServerControlMessage::TurnState(state) if state.phase == phase => {
                Some(state.turn_id.clone())
            }
            _ => None,
        })
        .expect("a turn ended")
}

/// The rows waiting for one companion.
async fn inbox(harness: &Harness) -> Vec<ene_store::work::InboxRecord> {
    harness
        .store
        .list_inbox(&companion_id())
        .await
        .expect("the inbox is readable")
}

#[tokio::test]
async fn a_second_message_ends_the_first_turn_before_the_second_starts() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());

    harness.send("ひとつめ").await;
    let first = harness.turn_id().await;
    gates.wait_started().await;

    harness.send("ふたつめ").await;
    gates.wait_started().await;
    gates.proceed().await;

    let first_events = harness.turn_events().await;
    let second_events = harness.turn_events().await;
    let second = turn_ending(&second_events, TurnPhase::Completed);

    assert_eq!(
        ending(&first_events).0,
        TurnPhase::Stopped,
        "the interrupted turn stops instead of answering"
    );
    assert_ne!(second, first, "the second message got its own turn");
    // The person's sentence is saved and numbered after the reply it cut off,
    // so it opens the window the second turn then follows.
    assert!(
        matches!(&second_events[0].message, ServerControlMessage::ChatMessage(message)
            if message.speaker_kind == SpeakerKind::User),
        "the interrupted reply is settled before the words that cut it off: {second_events:#?}"
    );
    assert_eq!(
        first_of(&second_events, &second),
        1,
        "the second turn starts after the first one is over: {second_events:#?}"
    );
    assert!(
        first_events
            .iter()
            .rposition(|frame| mentions(frame, &first))
            == Some(phase_at(&first_events, &first, TurnPhase::Stopped)),
        "nothing of the first turn arrives after it stopped"
    );
}

#[tokio::test]
async fn a_touch_is_dropped_while_a_turn_runs_and_taken_when_idle() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());

    harness.send("やあ").await;
    let _running = harness.turn_id().await;
    gates.wait_started().await;

    let busy = submit(
        &harness,
        stimulus(
            StimulusKind::PresenceTouch,
            Urgency::DropIfBusy,
            "t-1",
            "つん",
        ),
    )
    .await;
    assert!(!busy, "a turn is running, so the touch is dropped");

    gates.proceed().await;
    let first = harness.turn_events().await;
    assert_eq!(ending(&first).0, TurnPhase::Completed);

    let idle = submit(
        &harness,
        stimulus(
            StimulusKind::PresenceTouch,
            Urgency::DropIfBusy,
            "t-2",
            "つん",
        ),
    )
    .await;
    assert!(idle, "nothing holds the companion, so it speaks up");

    gates.wait_started().await;
    gates.proceed().await;
    let second = harness.turn_events().await;
    assert_eq!(ending(&second).0, TurnPhase::Completed);
}

#[tokio::test]
async fn background_is_kept_for_the_next_turn_and_never_answers() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;

    let kept = submit(
        &harness,
        stimulus(
            StimulusKind::PresenceObservation,
            Urgency::Background,
            "seen-1",
            "エディタに変更がある",
        ),
    )
    .await;
    assert!(kept);
    assert!(
        provider.requests().is_empty(),
        "a background reading never starts a turn"
    );

    let events = harness.exchange("やあ").await;
    assert_eq!(ending(&events).0, TurnPhase::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one turn, one model call");
    let messages = &requests[0].messages;
    assert_eq!(
        messages
            .iter()
            .filter(|message| message_role(message) == "system")
            .count(),
        1,
        "only the leading system message may have role system: {messages:#?}"
    );
    assert!(
        !message_text(&messages[0]).contains("エディタに変更がある"),
        "the reading never leaks into the cached system prompt"
    );
    let last = messages.last().expect("input");
    assert_eq!(message_role(last), "user");
    let ene_plugin_abi::model::Message::User { content } = last else {
        panic!("last message must be user");
    };
    assert!(
        content
            .first()
            .and_then(|p| p.as_text())
            .is_some_and(|t| t.contains("エディタに変更がある")),
        "the reading rides in the runtime context part of the final user message: {messages:#?}"
    );
    assert_eq!(
        content.last().and_then(|p| p.as_text()),
        Some("やあ"),
        "the person's words stay the last part"
    );

    let page = harness
        .kernel
        .list_history(Some(&companion_id()), None, 10)
        .await
        .expect("history");
    let texts: Vec<&str> = page
        .messages
        .iter()
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(texts, ["やあ", "うん。"], "the reading is not a message");
}

#[tokio::test]
async fn queued_news_answers_after_the_running_turn_in_one_go() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());

    harness.send("やあ").await;
    let _running = harness.turn_id().await;
    gates.wait_started().await;
    // The turn already inside the model call stays held; nothing after it is.
    provider.release_dialogue();

    let mut with_file = stimulus(
        StimulusKind::PresenceObservation,
        Urgency::Queue,
        "q-1",
        "予定の時間です",
    );
    with_file.attachments = vec![Attachment {
        name: "予定.txt".to_owned(),
        content: "10時に会議".to_owned(),
    }];
    submit(&harness, with_file).await;
    submit(
        &harness,
        stimulus(
            StimulusKind::PresenceObservation,
            Urgency::Queue,
            "q-2",
            "調べものが終わりました",
        ),
    )
    .await;
    assert_eq!(inbox(&harness).await.len(), 2, "both wait in the inbox");

    gates.proceed().await;
    let first = harness.turn_events().await;
    assert_eq!(ending(&first).0, TurnPhase::Completed);

    // The two rows go into the turn that follows the running one.
    let queued = harness.turn_events().await;
    assert_eq!(ending(&queued).0, TurnPhase::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "the two rows are one turn");
    let read = message_text(requests[1].messages.last().expect("input"));
    assert!(read.contains("予定の時間です"), "{read}");
    assert!(read.contains("調べものが終わりました"), "{read}");
    assert!(
        read.contains("10時に会議"),
        "the file reaches the model: {read}"
    );

    // The end a client sees is the end: the rows are gone and the companion is
    // idle, with nothing else in between.
    assert!(inbox(&harness).await.is_empty(), "the news was delivered");
    let taken = submit(
        &harness,
        stimulus(
            StimulusKind::PresenceTouch,
            Urgency::DropIfBusy,
            "t-1",
            "つん",
        ),
    )
    .await;
    assert!(taken, "nothing holds the companion once it is idle");
    harness.turn_events().await;
}

#[tokio::test]
async fn queued_news_waits_for_a_presence() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .disconnect_client(&ClientId::from(CLIENT))
        .await
        .expect("the device left");
    // A sensor keeps reporting to a companion no device shows.
    harness
        .kernel
        .connect_client(node_hello("sensor"))
        .await
        .expect("the sensor connects");
    let mut news = stimulus(
        StimulusKind::NodeEvent,
        Urgency::Queue,
        "q-1",
        "予定の時間です",
    );
    news.source_client_id = Some(ClientId::from("sensor"));
    news.target_companion_id = Some(companion_id());
    harness
        .kernel
        .submit_stimulus(&ClientId::from("sensor"), news)
        .await
        .expect("accepted");

    assert_eq!(
        inbox(&harness).await.len(),
        1,
        "the news waits for a device"
    );
    assert!(provider.requests().is_empty());

    let received = harness
        .kernel
        .connect_client(hello())
        .await
        .expect("the next device connects");
    assert_eq!(received, vec![companion_id()]);

    let events = harness.turn_events().await;
    assert_eq!(ending(&events).0, TurnPhase::Completed);
    assert!(inbox(&harness).await.is_empty());
}

#[tokio::test]
async fn queued_news_interrupted_before_anything_was_said_is_kept() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());

    submit(
        &harness,
        stimulus(
            StimulusKind::PresenceObservation,
            Urgency::Queue,
            "q-1",
            "予定の時間です",
        ),
    )
    .await;
    gates.wait_started().await;

    harness.send("まだかな").await;
    gates.wait_started().await;

    let rows = inbox(&harness).await;
    assert_eq!(rows.len(), 1, "the news was not lost");
    assert_eq!(rows[0].attempts, 1, "it waits for another try");
    assert!(rows[0].next_attempt_at.is_some());

    gates.proceed().await;
    let interrupted = harness.turn_events().await;
    assert_eq!(
        ending(&interrupted).0,
        TurnPhase::Stopped,
        "the queued turn never spoke"
    );
    let answer = harness.turn_events().await;
    assert_eq!(ending(&answer).0, TurnPhase::Completed);
}

#[tokio::test]
async fn an_old_turn_id_cannot_stop_the_turn_running_now() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;

    let first = harness.exchange("ひとつめ").await;
    let finished = turn_ending(&first, TurnPhase::Completed);

    provider.hold_dialogue(gates.clone());
    harness.send("ふたつめ").await;
    let _running = harness.turn_id().await;
    gates.wait_started().await;

    let error = harness
        .kernel
        .stop_turn(&finished)
        .await
        .expect_err("that turn is over");
    assert_eq!(error.reason, ErrorReason::NotFound);

    gates.proceed().await;
    let events = harness.turn_events().await;
    assert_eq!(
        ending(&events).0,
        TurnPhase::Completed,
        "the turn now running was not stopped"
    );
}

#[tokio::test]
async fn erasing_stops_a_turn_held_in_the_model_call() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());

    harness.send("やあ").await;
    let held = harness.turn_id().await;
    gates.wait_started().await;

    harness.kernel.erase_history(None).await.expect("erased");

    let error = harness
        .kernel
        .stop_turn(&held)
        .await
        .expect_err("the erased turn is over");
    assert_eq!(error.reason, ErrorReason::NotFound);

    let events = harness.turn_events().await;
    assert_eq!(ending(&events).0, TurnPhase::Stopped);
    let page = harness
        .kernel
        .list_history(Some(&companion_id()), None, 10)
        .await
        .expect("history");
    assert_eq!(page.messages.len(), 0, "nothing was saved afterwards");
}

#[tokio::test]
async fn a_companion_left_on_a_vanished_device_lands_on_the_next_presence() {
    let harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;
    // The person last had the companion on a phone that never comes back.
    harness
        .store
        .set_companion_presence(
            &companion_id(),
            Some(&ClientId::from("phone")),
            false,
            "2026-01-01T00:00:00Z",
        )
        .await
        .expect("the presence is stored");

    let kernel = Kernel::new(
        harness.store.clone(),
        SecretStore::memory(),
        harness.plugins.clone(),
    )
    .await
    .expect("the host reopens over the same store");
    let received = kernel.connect_client(hello()).await.expect("connected");

    assert_eq!(
        received,
        vec![companion_id()],
        "a device that never returns cannot keep the companion"
    );
}

#[tokio::test]
async fn a_hook_cannot_quiet_the_persons_words() {
    let hook = Arc::new(
        FakePlugin::hook("a.quiet")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![OnStimulusOutput::Mutate {
                patch: StimulusPatch {
                    urgency_downgrade: Some(Urgency::Background),
                    ..StimulusPatch::default()
                },
            }]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), hook]).await;

    let events = harness.exchange("やあ").await;

    assert_eq!(ending(&events).0, TurnPhase::Completed);
    assert_eq!(messages(&events).len(), 1, "the companion answered");
    assert_eq!(
        latest_user_text(provider.requests()[0].messages.last().expect("input")),
        "やあ",
        "the person's words are still what the model reads"
    );
}

#[tokio::test]
async fn calling_a_companion_mid_reply_keeps_the_turn_and_saves_its_reply() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .connect_client(phone_hello())
        .await
        .expect("the phone connects");
    provider.hold_dialogue(gates.clone());

    harness.send("やあ").await;
    let running = harness.turn_id().await;
    gates.wait_started().await;

    let epoch = harness
        .kernel
        .call_companion(&ClientId::from("phone"), &companion_id())
        .await
        .expect("the phone calls the companion");
    assert_eq!(epoch, 2, "the companion moved");

    gates.proceed().await;
    let frames = harness.turn_events().await;
    assert_eq!(
        turn_ending(&frames, TurnPhase::Completed),
        running,
        "the called companion finished its reply instead of stopping"
    );
    let phone = Some(ClientId::from("phone"));
    assert!(
        frames.iter().any(|frame| matches!(&frame.message,
            ServerControlMessage::TurnDelta(delta) if delta.turn_id == running && delta.cleared)
            && frame.to == phone),
        "the new presence is told to clear the display of the turn that moved: {frames:#?}"
    );
    assert!(
        frames
            .iter()
            .filter(|frame| matches!(&frame.message, ServerControlMessage::TurnDelta(_)))
            .all(|frame| frame.to == phone),
        "the reply is now drawn on the phone alone: {frames:#?}"
    );

    let page = harness
        .kernel
        .list_history(Some(&companion_id()), None, 10)
        .await
        .expect("history");
    let texts: Vec<&str> = page
        .messages
        .iter()
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(
        texts,
        ["やあ", "うん。"],
        "the reply is saved into the companion's own history"
    );
}

#[tokio::test]
async fn queued_news_past_its_deadline_is_dropped_instead_of_answered() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .disconnect_client(&ClientId::from(CLIENT))
        .await
        .expect("the device left");
    // A sensor keeps reporting to a companion no device shows.
    harness
        .kernel
        .connect_client(node_hello("sensor"))
        .await
        .expect("the sensor connects");

    let mut late = stimulus(
        StimulusKind::NodeEvent,
        Urgency::Queue,
        "q-late",
        "古い予定です",
    );
    late.source_client_id = Some(ClientId::from("sensor"));
    late.target_companion_id = Some(companion_id());
    late.expires_at = Some("2020-01-01T00:00:00Z".to_owned());
    harness
        .kernel
        .submit_stimulus(&ClientId::from("sensor"), late)
        .await
        .expect("accepted");
    let mut on_time = stimulus(
        StimulusKind::NodeEvent,
        Urgency::Queue,
        "q-now",
        "新しい予定です",
    );
    on_time.source_client_id = Some(ClientId::from("sensor"));
    on_time.target_companion_id = Some(companion_id());
    on_time.expires_at = Some("2999-01-01T00:00:00Z".to_owned());
    harness
        .kernel
        .submit_stimulus(&ClientId::from("sensor"), on_time)
        .await
        .expect("accepted");

    let rows = inbox(&harness).await;
    assert_eq!(rows.len(), 2, "both wait for a device");
    assert!(
        rows.iter()
            .any(|row| row.ttl_at.as_deref() == Some("2020-01-01T00:00:00Z")),
        "a queued stimulus keeps the deadline it named: {rows:?}"
    );

    // The device comes back: the row past its deadline is dropped, and the one
    // still worth delivering is answered.
    harness
        .kernel
        .connect_client(hello())
        .await
        .expect("the next device connects");
    let events = harness.turn_events().await;
    assert_eq!(ending(&events).0, TurnPhase::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one turn answered one row");
    let read = message_text(requests[0].messages.last().expect("input"));
    assert!(
        !read.contains("古い予定です"),
        "news past its deadline never reaches the model: {read}"
    );
    assert!(
        read.contains("新しい予定です"),
        "news still worth delivering does: {read}"
    );
    assert!(
        inbox(&harness).await.is_empty(),
        "the expired row is gone instead of waiting for another try"
    );
}
