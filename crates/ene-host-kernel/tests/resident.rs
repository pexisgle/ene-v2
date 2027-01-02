//! The resident loop: one turn at a time per companion, the four urgencies, the
//! SQLite inbox, moving a companion, and stopping or erasing a running turn.
//!
//! Every race here is staged with the provider's gates, never with a sleep.

#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on setup failure"
)]

mod support;

use ene_domain::{
    id::{ClientId, CompanionId, TurnId},
    safety::{Attachment, Stimulus, StimulusKind},
    types::{ErrorReason, SpeakerKind, Urgency},
};
use ene_host_kernel::{Frame, Kernel};
use ene_protocol::control::{ServerControlMessage, TurnPhase};
use ene_store::credentials::SecretStore;
use std::sync::Arc;
use support::*;

/// One stimulus of the kind and urgency under test.
fn stimulus(kind: StimulusKind, urgency: Urgency, id: &str, text: &str) -> Stimulus {
    Stimulus {
        kind,
        urgency,
        ..typed(id, text)
    }
}

/// Sends one stimulus as the person's device, answering whether a companion took
/// it up.
async fn submit(harness: &Harness, stimulus: Stimulus) -> bool {
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), stimulus)
        .await
        .expect("the stimulus is accepted")
}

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

#[tokio::test]
async fn a_second_message_ends_the_first_turn_before_the_second_starts() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);

    harness.send("ひとつめ").await;
    let first = harness.turn_id().await;
    gates.wait_started().await;
    harness.send("ふたつめ").await;
    gates.wait_started().await;
    gates.proceed().await;
    let first_events = harness.turn_events().await;
    let second_events = harness.turn_events().await;

    assert_eq!(
        phase(&first_events),
        TurnPhase::Stopped,
        "the interrupted turn stops instead of answering"
    );
    let second = turn_ending(&second_events, TurnPhase::Completed);
    assert_ne!(second, first, "the second message got its own turn");
    assert!(
        matches!(&second_events[0].message, ServerControlMessage::ChatMessage(message)
            if message.speaker_kind == SpeakerKind::User),
        "the interrupted reply is settled before the words that cut it off: {second_events:?}"
    );
    assert!(
        second_events
            .iter()
            .position(|frame| mentions(frame, &second))
            == Some(1),
        "the second turn starts after the first one is over: {second_events:?}"
    );
    assert!(
        first_events
            .iter()
            .rposition(|frame| mentions(frame, &first))
            .is_some_and(|last| {
                matches!(&first_events[last].message, ServerControlMessage::TurnState(state)
                    if state.phase == TurnPhase::Stopped)
            }),
        "nothing of the first turn arrives after it stopped"
    );
}

#[tokio::test]
async fn a_touch_is_dropped_while_a_turn_runs_and_taken_when_idle() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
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
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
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
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
}

#[tokio::test]
async fn background_readings_wait_for_the_next_turn_and_never_answer() {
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
    harness.exchange("やあ").await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one turn, one model call");
    let messages = &requests[0].messages;
    assert_eq!(
        messages
            .iter()
            .filter(|message| message_role(message) == "system")
            .count(),
        1,
        "only the leading system message may have role system"
    );
    assert!(
        !message_text(&messages[0]).contains("エディタに変更がある"),
        "the reading never leaks into the cached system prompt"
    );
    let input = messages.last().expect("the input");
    assert!(
        message_text(input).ends_with("やあ"),
        "the person's words stay the last part"
    );
    assert!(
        message_text(input).contains("エディタに変更がある"),
        "the reading rides in the runtime context of the final user message"
    );
    assert_eq!(
        harness.texts().await,
        ["やあ", "うん。"],
        "the reading is not a message"
    );
}

#[tokio::test]
async fn queued_news_answers_after_the_running_turn_in_one_go() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    gates.wait_started().await;
    // The turn already inside the model call stays held; nothing after it is.
    provider.release(Held::Dialogue);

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
    assert_eq!(harness.inbox().await.len(), 2, "both wait in the inbox");
    gates.proceed().await;
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
    // The two rows go into the turn that follows the running one.
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "the two rows are one turn");
    let read = message_text(requests[1].messages.last().expect("input"));
    for part in ["予定の時間です", "調べものが終わりました", "10時に会議"] {
        assert!(read.contains(part), "{part} reaches the model: {read}");
    }
    assert!(harness.inbox().await.is_empty(), "the news was delivered");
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
        harness.inbox().await.len(),
        1,
        "the news waits for a device"
    );
    assert!(
        provider.requests().is_empty(),
        "no model call should run while offline"
    );
    let received = harness
        .kernel
        .connect_client(hello())
        .await
        .expect("the next device connects");

    assert_eq!(received, vec![companion_id()]);
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
    assert!(
        harness.inbox().await.is_empty(),
        "the inbox should drain once delivered"
    );
}

#[tokio::test]
async fn queued_news_interrupted_before_anything_was_said_is_kept() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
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

    let rows = harness.inbox().await;
    assert_eq!(rows.len(), 1, "the news was not lost");
    assert_eq!(rows[0].attempts, 1, "it waits for another try");
    assert!(rows[0].next_attempt_at.is_some());
    gates.proceed().await;
    assert_eq!(
        phase(&harness.turn_events().await),
        TurnPhase::Stopped,
        "the queued turn never spoke"
    );
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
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
    harness
        .kernel
        .connect_client(node_hello("sensor"))
        .await
        .expect("the sensor connects");
    for (id, text, expires_at) in [
        ("q-late", "古い予定です", "2020-01-01T00:00:00Z"),
        ("q-now", "新しい予定です", "2999-01-01T00:00:00Z"),
    ] {
        let mut news = stimulus(StimulusKind::NodeEvent, Urgency::Queue, id, text);
        news.source_client_id = Some(ClientId::from("sensor"));
        news.target_companion_id = Some(companion_id());
        news.expires_at = Some(expires_at.to_owned());
        harness
            .kernel
            .submit_stimulus(&ClientId::from("sensor"), news)
            .await
            .expect("accepted");
    }
    let rows = harness.inbox().await;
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
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one turn answered one row");
    let read = message_text(requests[0].messages.last().expect("input"));
    assert!(
        !read.contains("古い予定です"),
        "news past its deadline never reaches the model: {read}"
    );
    assert!(read.contains("新しい予定です"), "{read}");
    assert!(
        harness.inbox().await.is_empty(),
        "the expired row is gone instead of waiting for another try"
    );
}

#[tokio::test]
async fn an_old_turn_id_cannot_stop_the_turn_running_now() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let first = harness.exchange("ひとつめ").await;
    let finished = turn_ending(&first, TurnPhase::Completed);

    provider.hold(Held::Dialogue, &gates);
    harness.send("ふたつめ").await;
    gates.wait_started().await;
    let error = harness
        .kernel
        .stop_turn(&finished)
        .await
        .expect_err("that turn is over");
    gates.proceed().await;

    assert_eq!(error.reason, ErrorReason::NotFound);
    assert_eq!(
        phase(&harness.turn_events().await),
        TurnPhase::Completed,
        "the turn now running was not stopped"
    );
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
        harness.settings.clone(),
        SecretStore::memory(),
        harness.plugins.clone(),
        None,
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
async fn calling_a_companion_mid_reply_hands_the_turn_over_and_no_old_text_is_drawn_again() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .connect_client(phone_hello())
        .await
        .expect("the phone connects");
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    let running = harness.turn_id().await;
    gates.wait_started().await;

    let epoch = harness
        .kernel
        .call_companion(&ClientId::from("phone"), &companion_id())
        .await
        .expect("the phone calls the companion");
    gates.proceed().await;
    let frames = harness.turn_events().await;

    assert_eq!(epoch, 2, "the companion moved");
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
        "the new presence is told to clear the display of the turn that moved"
    );
    assert!(
        frames
            .iter()
            .filter(|frame| matches!(&frame.message, ServerControlMessage::TurnDelta(_)))
            .all(|frame| frame.to == phone),
        "the reply is now drawn on the phone alone"
    );
    assert_eq!(
        harness.texts().await,
        ["やあ", "うん。"],
        "the reply is saved into the companion's own history"
    );

    // A turn that already finished is never handed over, so no old text is
    // redrawn on the next presence.
    harness
        .kernel
        .call_companion(&ClientId::from(CLIENT), &companion_id())
        .await
        .expect("the desk calls it back");
    assert_eq!(
        harness
            .waiting()
            .iter()
            .filter(|frame| matches!(&frame.message, ServerControlMessage::TurnDelta(_)))
            .count(),
        0,
        "a finished turn leaves nothing to redraw"
    );
}

#[tokio::test]
async fn a_dismissed_companion_draws_nothing_while_its_reply_keeps_being_written() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::SayAndTool {
            text: "ここまで",
            name: "session_search",
            arguments: serde_json::json!({}),
        },
        Step::Text(vec!["のこり"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    gates.wait_started().await;
    gates.proceed().await;
    gates.wait_started().await; // the model is asked again after the tool

    // The person puts the companion to rest in the middle of its reply, so no
    // presence holds it any more.
    harness
        .kernel
        .dismiss_companion(&ClientId::from(CLIENT), &companion_id())
        .await
        .expect("the holder may put it to rest");
    let drawn_before = harness.waiting();
    assert_eq!(
        harness.kernel.subscribe().active_turns[0].buffered_text,
        "ここまで",
        "the first part is still held"
    );
    gates.proceed().await;
    let events = harness.turn_events().await;

    assert!(
        delta_text(&events).is_empty(),
        "a companion nobody holds draws nothing on every device"
    );
    assert_eq!(
        messages(&events).pop().expect("the reply was saved").text,
        "ここまでのこり",
        "the text is still buffered while no presence draws it"
    );
    let _ = drawn_before;
}

#[tokio::test]
async fn the_same_utterance_is_stored_once() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let client = ClientId::from(CLIENT);
    // The device resends what it already sent, twice at once and again after a
    // restart, as a phone that lost its connection does.
    let (first, second) = tokio::join!(
        harness
            .kernel
            .submit_stimulus(&client, typed("m-1", "やあ")),
        harness
            .kernel
            .submit_stimulus(&client, typed("m-1", "やあ")),
    );
    assert!(first.expect("accepted"), "the sentence was taken up");
    assert!(second.expect("accepted"), "a resend is accepted too");
    harness.turn_events().await;

    harness.restart(vec![provider.clone()]).await;
    assert!(
        harness
            .kernel
            .submit_stimulus(&client, typed("m-1", "やあ"))
            .await
            .expect("accepted"),
        "a resend across a restart is accepted without running again"
    );

    assert_eq!(harness.texts().await, ["やあ", "うん。"], "stored once");
    assert_eq!(provider.requests().len(), 1, "no second model call");
}

#[tokio::test]
async fn a_client_that_holds_no_companion_cannot_put_words_in_its_mouth() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider).await;
    let (client, companion) = (ClientId::from(CLIENT), companion_id());
    // A node-only client has no companion to speak to.
    harness
        .kernel
        .connect_client(node_hello("sensor"))
        .await
        .expect("the node connects");
    let from_node = harness
        .kernel
        .submit_stimulus(&ClientId::from("sensor"), typed("m-0", "こんにちは"))
        .await
        .expect_err("a node may not put words in the person's mouth");
    assert_eq!(from_node.reason, ErrorReason::NotPresent);

    // Nor does a dismissed companion take words.
    harness
        .kernel
        .dismiss_companion(&client, &companion)
        .await
        .expect("dismissed");
    let refused = harness
        .kernel
        .submit_stimulus(&client, typed("m-1", "いる？"))
        .await
        .expect_err("nobody is here");
    assert_eq!(refused.reason, ErrorReason::NotPresent);

    // Once it is called back, the very same message is accepted and answered.
    harness
        .kernel
        .call_companion(&client, &companion)
        .await
        .expect("called");
    harness
        .kernel
        .submit_stimulus(&client, typed("m-1", "いる？"))
        .await
        .expect("accepted");
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
    assert_eq!(harness.texts().await, ["いる？", "うん。"]);
}

#[tokio::test]
async fn stopping_the_kernel_closes_a_running_turn_as_stopped() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["途中です"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    gates.wait_started().await;

    let stopped = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        harness.kernel.shutdown(),
    )
    .await;

    assert!(stopped.is_ok(), "the kernel stops in time");
    let turns = harness.turns().await;
    let (record, _steps) = turns.last().expect("the turn was recorded");
    assert_eq!(
        record.state, "stopped",
        "a turn the stop cut short is stopped, not failed"
    );
    assert!(
        record.failure_reason.is_none(),
        "{:?}",
        record.failure_reason
    );
    assert!(record.ended_at.is_some(), "its record was closed");
    assert_eq!(provider.stops.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn deleting_a_companion_that_is_talking_is_refused() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    gates.wait_started().await;

    let error = harness
        .kernel
        .delete_companion(&companion_id(), false)
        .await
        .expect_err("a companion that is talking cannot be deleted");

    assert_eq!(error.reason, ErrorReason::Conflict);
    assert_eq!(
        harness
            .kernel
            .list_companions()
            .await
            .expect("companions")
            .len(),
        1,
        "nothing was deleted"
    );
    assert_eq!(
        harness.kernel.subscribe().active_turns.len(),
        1,
        "it is still answering"
    );
    gates.proceed().await;
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
    harness
        .kernel
        .delete_companion(&companion_id(), false)
        .await
        .expect("the deletion works once the reply is over");
    assert!(
        harness
            .kernel
            .list_companions()
            .await
            .expect("companions")
            .is_empty(),
        "the deleted companion should be gone"
    );
}
