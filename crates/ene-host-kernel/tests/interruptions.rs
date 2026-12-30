//! What a companion already showed the person is never thrown away: a reply cut
//! off by a stop, by talking over it or by a failure keeps the text that was on
//! the screen, is numbered before the sentence that interrupted it, and is
//! carried into the next prompt.
//!
//! A reply is cut off deterministically with `Step::Hang`, a model call that
//! streams some text and then never answers.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use ene_domain::{
    id::{ClientId, CompanionId, UtteranceId},
    safety::{Stimulus, StimulusKind},
    types::{ErrorReason, Risk, SpeakerKind, Urgency},
};
use ene_host_kernel::{Frame, Kernel};
use ene_plugin_abi::descriptor::HookEvent;
use ene_protocol::control::{ServerControlMessage, TurnPhase};
use ene_store::{timeline::StoredMessage, turns::TurnStepKind};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use support::*;

/// The text one companion's timeline holds, oldest first.
async fn history(harness: &Harness) -> Vec<StoredMessage> {
    harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 30)
        .await
        .expect("the history is readable")
        .messages
}

/// What one companion's timeline holds, oldest first.
fn texts(messages: &[StoredMessage]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.text.as_str())
        .collect()
}

/// The messages the model was handed in one request, as `<role>` and its text.
fn request(provider: &FakePlugin, index: usize) -> Vec<(String, String)> {
    provider.requests()[index]
        .messages
        .iter()
        .map(|message| (message_role(message).to_owned(), message_text(message)))
        .collect()
}

/// Where one message with `text` and `role` sits in the request.
fn position(request: &[(String, String)], role: &str, text: &str) -> usize {
    request
        .iter()
        .position(|(seen, said)| {
            seen == role
                && (said == text
                    || (role == "user"
                        && said.starts_with("[実行時コンテキスト]\n")
                        && said.ends_with(&format!("\n{text}"))))
        })
        .unwrap_or_else(|| panic!("{role} {text:?} is not in the prompt: {request:#?}"))
}

/// How many messages of the request say `text`.
fn mentions(request: &[(String, String)], text: &str) -> usize {
    request.iter().filter(|(_, said)| said == text).count()
}

/// Waits until the companion is quiet again with its last word answered.
async fn settle(harness: &Harness) -> Vec<StoredMessage> {
    for _ in 0..500 {
        let messages = history(harness).await;
        let quiet = harness.kernel.subscribe().active_turns.is_empty();
        if quiet
            && messages
                .last()
                .is_some_and(|message| message.speaker_kind == SpeakerKind::Companion)
        {
            return messages;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the companion never settled");
}

/// Everything one turn sent, the frames read before it and the frames after it.
async fn until_shown(harness: &mut Harness, text: &str) -> Vec<Frame> {
    harness
        .events_until(|frame| {
            matches!(&frame.message, ServerControlMessage::TurnDelta(delta) if delta.text == text)
        })
        .await
}

#[tokio::test]
async fn talking_over_a_reply_keeps_the_text_the_person_already_saw() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Hang(vec!["昨日の映画はね、"]),
        Step::Text(vec!["うん。"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;

    harness.send("映画どうだった？").await;
    let mut frames = until_shown(&mut harness, "昨日の映画はね、").await;
    // The person talks over the reply before the model has finished it.
    harness.send("ごめん、今それどころじゃない").await;

    let mut cut_off = harness.turn_events().await;
    assert_eq!(
        ending(&cut_off).0,
        TurnPhase::Stopped,
        "the reply that was talked over stops"
    );
    let saved = messages(&cut_off);
    assert_eq!(saved.len(), 1, "what the person saw is saved");
    assert_eq!(saved[0].text, "昨日の映画はね、");
    assert!(saved[0].interrupted, "the reply says it was cut off");
    frames.append(&mut cut_off);

    // The reply was settled before the words that interrupted it.
    let answered = harness.turn_events().await;
    assert_eq!(ending(&answered).0, TurnPhase::Completed);
    let history = history(&harness).await;
    assert_eq!(
        texts(&history),
        [
            "映画どうだった？",
            "昨日の映画はね、",
            "ごめん、今それどころじゃない",
            "うん。",
        ],
        "the cut-off reply keeps its place in the timeline"
    );
    assert!(history[1].interrupted);
    assert!(!history[3].interrupted);

    // The next prompt carries the cut-off text once, between the two things the
    // person said.
    let second = request(&provider, 1);
    let first_words = position(&second, "user", "映画どうだった？");
    let carried = position(&second, "assistant", "昨日の映画はね、");
    let second_words = position(&second, "user", "ごめん、今それどころじゃない");
    assert!(
        first_words < carried && carried < second_words,
        "the cut-off reply is replayed between the person's two messages: {second:#?}"
    );
    assert_eq!(mentions(&second, "昨日の映画はね、"), 1);
}

#[tokio::test]
async fn a_stop_by_turn_id_keeps_what_the_reply_already_showed() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Hang(vec!["昨日の映画はね、"])]),
    );
    let mut harness = Harness::start(provider).await;

    harness.send("映画どうだった？").await;
    let turn_id = harness.turn_id().await;
    let mut frames = until_shown(&mut harness, "昨日の映画はね、").await;
    harness
        .kernel
        .stop_turn(&turn_id)
        .await
        .expect("the turn is running");

    frames.extend(harness.turn_events().await);
    assert_eq!(ending(&frames).0, TurnPhase::Stopped);
    let saved = messages(&frames);
    assert_eq!(saved.len(), 1, "the reply was kept, not dropped");
    assert_eq!(saved[0].text, "昨日の映画はね、");
    assert!(saved[0].interrupted, "a stopped reply says it was cut off");
    assert_eq!(
        texts(&history(&harness).await),
        ["映画どうだった？", "昨日の映画はね、"]
    );
}

#[tokio::test]
async fn a_stop_by_utterance_keeps_what_the_reply_already_showed() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Hang(vec!["昨日の映画はね、"])]),
    );
    let mut harness = Harness::start(provider).await;

    let utterance_id = harness.send("映画どうだった？").await;
    let mut frames = until_shown(&mut harness, "昨日の映画はね、").await;
    harness
        .kernel
        .stop_utterance(&UtteranceId::from(utterance_id))
        .await
        .expect("the words are stored");

    frames.extend(harness.turn_events().await);
    assert_eq!(ending(&frames).0, TurnPhase::Stopped);
    let saved = messages(&frames);
    assert_eq!(saved.len(), 1);
    assert!(saved[0].interrupted);
    assert_eq!(saved[0].text, "昨日の映画はね、");
}

#[tokio::test]
async fn a_cut_off_second_round_does_not_repeat_the_first_one() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_tools(vec![head_tool(
                "session_search",
                false,
                Risk::ReadOnly,
                false,
            )])
            .with_script(vec![
                Step::SayAndTool {
                    text: "一回目に話したこと",
                    name: "session_search",
                    arguments: serde_json::json!({ "query": "映画" }),
                },
                Step::Hang(vec!["二回目に話したこと"]),
                Step::Text(vec!["うん。"]),
            ]),
    );
    let mut harness = Harness::start(provider.clone()).await;

    harness.send("映画どうだった？").await;
    let mut frames = until_shown(&mut harness, "二回目に話したこと").await;
    harness.send("それで？").await;
    frames.extend(harness.turn_events().await);
    assert_eq!(ending(&frames).0, TurnPhase::Stopped);
    assert_eq!(
        texts(&history(&harness).await)[1],
        "一回目に話したこと二回目に話したこと",
        "the reply keeps everything it showed"
    );
    let _answered = harness.turn_events().await;

    // The round that finished is replayed as it was recorded, and only what the
    // unfinished round showed is added to it.
    let second = request(&provider, provider.requests().len() - 1);
    let first_round = position(&second, "assistant", "一回目に話したこと");
    let cut_round = position(&second, "assistant", "二回目に話したこと");
    assert!(first_round < cut_round, "{second:#?}");
    assert_eq!(
        mentions(&second, "一回目に話したこと"),
        1,
        "the finished round is not repeated: {second:#?}"
    );
    assert_eq!(
        mentions(&second, "二回目に話したこと"),
        1,
        "the cut-off round is carried once: {second:#?}"
    );
}

#[tokio::test]
async fn a_stop_before_anything_was_shown_saves_no_reply() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Hang(Vec::new())]));
    let mut harness = Harness::start(provider).await;

    harness.send("やあ").await;
    let turn_id = harness.turn_id().await;
    harness
        .kernel
        .stop_turn(&turn_id)
        .await
        .expect("the turn is running");

    let frames = harness.turn_events().await;
    assert_eq!(ending(&frames).0, TurnPhase::Stopped);
    assert!(
        messages(&frames).is_empty(),
        "a reply nobody saw is not a reply"
    );
    assert_eq!(
        texts(&history(&harness).await),
        ["やあ"],
        "the person's words stay, because they stopped it themselves"
    );
    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the turn records");
    let (record, steps) = turns.last().expect("the turn was recorded");
    assert_eq!(record.state, "stopped");
    assert!(
        steps.iter().all(|step| step.kind == TurnStepKind::Input),
        "no round was recorded, so no reply step either: {steps:#?}"
    );
}

#[tokio::test]
async fn a_failure_after_speaking_keeps_the_text_and_takes_nothing_back() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::BreakOff("途中まで話した")]),
    );
    let mut harness = Harness::start(provider.clone()).await;

    let frames = harness.exchange("これを調べて").await;
    let (phase, failure) = ending(&frames);
    assert_eq!(phase, TurnPhase::Failed);
    assert_eq!(
        failure.expect("a failure says why").retracted_text,
        None,
        "the words were answered, so they are not handed back"
    );
    let saved = messages(&frames);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].text, "途中まで話した");
    assert!(saved[0].interrupted);
    assert_eq!(
        texts(&history(&harness).await),
        ["これを調べて", "途中まで話した"]
    );

    // A failure before anything was shown still takes the words back.
    provider.push_script(vec![Step::Fail("the model fell over")]);
    let failed = harness.exchange("もう一回").await;
    assert_eq!(
        ending(&failed)
            .1
            .expect("a failure says why")
            .retracted_text
            .as_deref(),
        Some("もう一回")
    );
    assert_eq!(
        texts(&history(&harness).await),
        ["これを調べて", "途中まで話した"],
        "the unanswered words went back to the person"
    );
}

#[tokio::test]
async fn the_phase_only_turns_to_speaking_when_something_is_shown() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["おはよう"]),
        Step::Text(vec!["[[silent]]"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());

    harness.send("おはよう").await;
    gates.wait_started().await;
    assert_eq!(
        harness.kernel.subscribe().active_turns[0].phase,
        TurnPhase::Thinking,
        "the model has shown nothing yet"
    );

    provider.release_dialogue();
    gates.proceed().await;
    let frames = harness.turn_events().await;
    assert_eq!(
        phases(&frames),
        vec![
            TurnPhase::Thinking,
            TurnPhase::Speaking,
            TurnPhase::Completed
        ]
    );
    let speaking = frames
        .iter()
        .position(|frame| {
            matches!(&frame.message, ServerControlMessage::TurnState(state)
                if state.phase == TurnPhase::Speaking)
        })
        .expect("the turn said it was speaking");
    let shown = frames
        .iter()
        .position(|frame| matches!(&frame.message, ServerControlMessage::TurnDelta(_)))
        .expect("the reply was shown");
    assert!(
        speaking < shown,
        "the phase comes before the text it announces: {frames:#?}"
    );

    // A deliberate silence never says it is speaking.
    let silent = harness.exchange("いる？").await;
    assert_eq!(
        phases(&silent),
        vec![TurnPhase::Thinking, TurnPhase::Completed],
        "a silent answer never reports speaking"
    );
}

#[tokio::test]
async fn three_messages_in_a_row_all_land_in_order() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["うん。"]),
        Step::Text(vec!["そうだね。"]),
        Step::Text(vec!["まだ話すよ。"]),
        Step::Text(vec!["おしまい。"]),
    ]));
    let mut harness = Harness::start(provider).await;

    harness.send("いち").await;
    harness.send("に").await;
    harness.send("さん").await;

    let history = settle(&harness).await;
    let said: Vec<&str> = history
        .iter()
        .filter(|message| message.speaker_kind == SpeakerKind::User)
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(
        said,
        ["いち", "に", "さん"],
        "nothing was lost or reordered"
    );
    // Each reply sits after the person's words of its own turn.
    let mut said_seen = 0;
    for message in &history {
        match message.speaker_kind {
            SpeakerKind::User => said_seen += 1,
            SpeakerKind::Companion => assert!(said_seen > 0, "a reply before any words"),
            SpeakerKind::System => {}
        }
    }
    assert_eq!(
        history.last().map(|message| message.speaker_kind),
        Some(SpeakerKind::Companion),
        "the last thing said was answered"
    );
}

#[tokio::test]
async fn two_companions_in_one_room_route_to_one_speaker_and_both_witness() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["うん。"]),
        Step::Text(vec!["そうだね。"]),
        Step::Text(vec!["まだ話すよ。"]),
        Step::Text(vec!["おしまい。"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    // A second companion sits on the same presence.
    harness
        .kernel
        .put_companion(companion_named("mio"), 0)
        .await
        .expect("the second companion exists");
    harness
        .kernel
        .connect_client(hello())
        .await
        .expect("the room is joined");

    // Principle 5: an unaddressed message selects ONE speaker via round-robin
    // instead of running both full-context models in parallel.
    harness.send("みんな元気？").await;
    let _first = harness.turn_events().await;
    harness.send("もう一回").await;
    let _second = harness.turn_events().await;

    let history = settle(&harness).await;
    let speakers: Vec<CompanionId> = history
        .iter()
        .filter(|message| message.speaker_kind == SpeakerKind::Companion)
        .filter_map(|message| message.companion_id.clone())
        .collect();
    assert_eq!(
        speakers.len(),
        2,
        "one reply per utterance: {:?}",
        texts(&history)
    );
    assert_ne!(
        speakers[0], speakers[1],
        "round-robin rotates across co-present companions: {speakers:?}"
    );
    // Both companions still witness every message in their timelines.
    for msg in &history {
        assert_eq!(
            msg.witness_companion_ids.len(),
            2,
            "both companions witness the shared conversation: {msg:?}"
        );
    }

    // Explicit name mention routes directly to that companion.
    harness.send("mio、おはよう").await;
    let _third = harness.turn_events().await;
    let after = settle(&harness).await;
    assert_eq!(
        after.last().and_then(|m| m.companion_id.as_ref()),
        Some(&CompanionId::from("mio")),
        "named mention routes to mio"
    );
    assert_eq!(
        provider.requests().len(),
        3,
        "three utterances produced exactly three model calls"
    );
}

#[tokio::test]
async fn a_queued_stimulus_waiting_when_the_person_spoke_reaches_the_next_prompt() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Hang(vec!["昨日の映画はね、"]),
        Step::Text(vec!["うん。"]),
        Step::Text(vec!["わかった。"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;

    harness.send("映画どうだった？").await;
    let mut cut_off = until_shown(&mut harness, "昨日の映画はね、").await;
    // News that is not the person's words waits for its turn while the reply
    // runs.
    harness
        .kernel
        .submit_stimulus(
            &ClientId::from(CLIENT),
            stimulus(
                StimulusKind::ScheduleDue,
                Urgency::Queue,
                "q-1",
                "予定の時間です",
            ),
        )
        .await
        .expect("the news is accepted");

    // The person speaks again, cutting the reply off.
    harness.send("ちょっと待って").await;
    cut_off.extend(harness.turn_events().await);
    assert_eq!(ending(&cut_off).0, TurnPhase::Stopped);
    let answer = harness.turn_events().await;
    assert_eq!(
        ending(&answer).0,
        TurnPhase::Completed,
        "the person's next words are answered before the waiting news"
    );
    let news = harness.turn_events().await;
    assert_eq!(ending(&news).0, TurnPhase::Completed);

    let requests = provider.requests();
    let carried = requests
        .iter()
        .position(|request| {
            request
                .messages
                .last()
                .is_some_and(|message| message_text(message).contains("予定の時間です"))
        })
        .expect("the waiting news reached a prompt");
    assert_eq!(
        carried,
        2,
        "the news is the very next turn after the person's: {:?}",
        requests
            .iter()
            .map(|request| message_text(request.messages.last().expect("input")))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        texts(&history(&harness).await),
        [
            "映画どうだった？",
            "昨日の映画はね、",
            "ちょっと待って",
            "うん。",
            "わかった。",
        ],
        "the news is a turn record, not something the person said"
    );
}

#[tokio::test]
async fn a_stop_sent_while_the_hooks_run_still_stops_the_turn() {
    let hook =
        Arc::new(FakePlugin::hook("a.guard").registering_on(&[HookEvent::OnStimulus], false, 100));
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Hang(vec!["うん。"])]),
    );
    let mut harness = Harness::start_with(vec![provider, hook.clone()]).await;
    let gates = Gates::new();
    hook.hold_stimuli(gates.clone());

    let utterance_id = UtteranceId::new_uuid();
    let stimulus = Stimulus {
        expires_at: None,
        id: utterance_id.to_string(),
        ..typed("", "やあ")
    };
    let kernel: Kernel = harness.kernel.clone();
    let submitting = tokio::spawn(async move {
        kernel
            .submit_stimulus(&ClientId::from(CLIENT), stimulus)
            .await
    });
    gates.wait_started().await;
    // The words are stored before the hooks run, so they can be stopped while
    // the hook is still thinking.
    harness
        .kernel
        .stop_utterance(&utterance_id)
        .await
        .expect("the words are stored");
    gates.proceed().await;
    hook.release_stimuli();
    assert!(
        submitting
            .await
            .expect("the submit finished")
            .expect("the words are accepted"),
        "a companion took the words up"
    );

    let frames = harness.turn_events().await;
    assert_eq!(
        ending(&frames).0,
        TurnPhase::Stopped,
        "the stop was not lost while the hooks ran: {frames:#?}"
    );
    let history = history(&harness).await;
    assert_eq!(
        history
            .iter()
            .filter(|message| message.speaker_kind == SpeakerKind::User)
            .count(),
        1,
        "the person's words are kept once"
    );
}

#[tokio::test]
async fn a_message_that_answers_another_wakes_the_next_turn_without_its_utterance() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["うん。"]),
        Step::Text(vec!["そうだね。"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("やあ").await;
    // A schedule's news is not the person speaking: the reply it wakes names no
    // utterance and no device.
    harness
        .kernel
        .submit_stimulus(
            &ClientId::from(CLIENT),
            stimulus(
                StimulusKind::ScheduleDue,
                Urgency::Queue,
                "q-1",
                "予定の時間です",
            ),
        )
        .await
        .expect("the news is accepted");
    let news = harness.turn_events().await;
    assert_eq!(ending(&news).0, TurnPhase::Completed);
    let reply = messages(&news)
        .pop()
        .expect("the companion answered the news");
    assert_eq!(
        reply.origin_utterance_id, None,
        "the news is not the person's words"
    );
    assert_eq!(reply.origin_client_id, None);
    // The reply that answers the person does name them.
    let first = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history")
        .messages
        .into_iter()
        .find(|message| message.speaker_kind == SpeakerKind::Companion && message.text == "うん。")
        .expect("the first reply");
    assert!(first.origin_utterance_id.is_some());
}

#[tokio::test]
async fn deleting_a_companion_that_is_talking_is_refused() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["うん。"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());

    harness.send("やあ").await;
    gates.wait_started().await;
    let error = harness
        .kernel
        .delete_companion(&CompanionId::from(COMPANION), false)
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
    let events = harness.turn_events().await;
    assert_eq!(ending(&events).0, TurnPhase::Completed);
    harness
        .kernel
        .delete_companion(&CompanionId::from(COMPANION), false)
        .await
        .expect("the deletion works once the reply is over");
    assert!(
        harness
            .kernel
            .list_companions()
            .await
            .expect("companions")
            .is_empty()
    );
}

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
