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
    types::{ErrorReason, Risk, SpeakerKind, Urgency},
};
use ene_host_kernel::Frame;
use ene_plugin_abi::descriptor::HookEvent;
use ene_protocol::control::{ServerControlMessage, TurnPhase};
use ene_store::turns::TurnStepKind;
use std::sync::Arc;
use support::*;

/// Waits until the reply has shown `text`, keeping every frame so far.
async fn until_shown(harness: &mut Harness, text: &str) -> Vec<Frame> {
    harness
        .events_until(|frame| {
            matches!(&frame.message, ServerControlMessage::TurnDelta(delta) if delta.text == text)
        })
        .await
}

/// A provider whose reply is cut off after its first words.
fn cut_off() -> Arc<FakePlugin> {
    Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Hang(vec!["昨日の映画はね、"]),
        Step::Text(vec!["うん。"]),
    ]))
}

#[tokio::test]
async fn stopping_a_reply_keeps_the_text_the_person_already_saw() {
    for case in ["by turn id", "by utterance", "by talking over it"] {
        let provider = cut_off();
        let mut harness = Harness::start(provider.clone()).await;
        let said = harness.send("映画どうだった？").await;
        let turn_id = harness.turn_id().await;
        let mut frames = until_shown(&mut harness, "昨日の映画はね、").await;

        match case {
            "by turn id" => harness
                .kernel
                .stop_turn(&turn_id)
                .await
                .expect("the turn is running"),
            "by utterance" => harness
                .kernel
                .stop_utterance(&UtteranceId::from(said))
                .await
                .expect("the words are stored"),
            _ => {
                harness.send("ごめん、今それどころじゃない").await;
            }
        }
        frames.extend(harness.turn_events().await);

        assert_eq!(phase(&frames), TurnPhase::Stopped, "{case}: the turn stops");
        let saved = messages(&frames);
        assert_eq!(saved.len(), 1, "{case}: what the person saw is saved once");
        assert_eq!(saved[0].text, "昨日の映画はね、", "{case}");
        assert!(
            saved[0].interrupted,
            "{case}: the reply says it was cut off"
        );
        let history = harness.texts().await;
        assert_eq!(
            history[..2],
            ["映画どうだった？", "昨日の映画はね、"],
            "{case}: the cut-off reply keeps its place in the timeline"
        );
        if case == "by talking over it" {
            // The reply was settled before the words that cut it off.
            assert_eq!(history[2], "ごめん、今それどころじゃない", "{case}");
            until("the interrupting words are answered", || async {
                (provider.requests().len() > 1).then_some(())
            })
            .await;
            let second = asked(&provider.requests().pop().expect("the next turn was sent"));
            assert!(
                second.contains("昨日の映画はね、"),
                "{case}: the next prompt carries the cut-off reply between the two things said: \
                 {second}"
            );
            harness.turn_events().await;
        }
    }
}

#[tokio::test]
async fn stopping_an_utterance_the_store_never_saw_is_refused() {
    let mut harness = Harness::start(cut_off()).await;

    let unknown = harness
        .kernel
        .stop_utterance(&UtteranceId::new_uuid())
        .await
        .expect_err("this host never saw that utterance");
    assert_eq!(unknown.reason, ErrorReason::NotFound);

    let said = harness.send("やあ").await;
    harness
        .kernel
        .stop_utterance(&UtteranceId::from(said))
        .await
        .expect("the stored utterance is known");
    harness.turn_events().await;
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

    assert_eq!(phase(&frames), TurnPhase::Stopped);
    assert_eq!(
        harness.texts().await[1],
        "一回目に話したこと二回目に話したこと",
        "the reply keeps everything it showed"
    );
    harness.turn_events().await;
    let second = asked(&request(
        &provider,
        provider.requests().len().saturating_sub(1),
    ));
    assert_eq!(
        second.matches("一回目に話したこと").count(),
        1,
        "the finished round is replayed as it was recorded, once: {second}"
    );
    assert_eq!(
        second.matches("二回目に話したこと").count(),
        1,
        "only what the unfinished round showed is added to it: {second}"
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

    assert_eq!(phase(&frames), TurnPhase::Stopped);
    assert!(
        messages(&frames).is_empty(),
        "a reply nobody saw is not a reply"
    );
    assert_eq!(
        harness.texts().await,
        ["やあ"],
        "the person's words stay, because they stopped it themselves"
    );
    let turns = harness.turns().await;
    let (record, steps) = turns.last().expect("the turn was recorded");
    assert_eq!(record.state, "stopped");
    assert!(
        steps.iter().all(|step| step.kind == TurnStepKind::Input),
        "no round was recorded, so no reply step either: {steps:?}"
    );
}

#[tokio::test]
async fn a_failure_after_speaking_keeps_the_text_and_takes_nothing_back() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::BreakOff("途中まで話した")]),
    );
    let mut harness = Harness::start(provider.clone()).await;

    let frames = harness.exchange("これを調べて").await;

    let (ended, failure) = ending(&frames);
    assert_eq!(ended, TurnPhase::Failed);
    assert_eq!(
        failure.expect("a failure says why").retracted_text,
        None,
        "the words were answered, so they are not handed back"
    );
    let saved = messages(&frames);
    assert_eq!(saved[0].text, "途中まで話した");
    assert!(saved[0].interrupted);
    assert_eq!(
        harness.texts().await,
        ["これを調べて", "途中まで話した"],
        "the shown text stays"
    );
}

#[tokio::test]
async fn the_phase_turns_to_speaking_only_when_something_is_shown() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["おはよう"]),
        Step::Text(vec!["[[silent]]"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);

    harness.send("おはよう").await;
    gates.wait_started().await;
    assert_eq!(
        harness.kernel.subscribe().active_turns[0].phase,
        TurnPhase::Thinking,
        "the model has shown nothing yet"
    );
    provider.release(Held::Dialogue);
    gates.proceed().await;
    let frames = harness.turn_events().await;

    assert_eq!(
        phases(&frames),
        [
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
        "the phase comes before the text it announces"
    );

    let silent = harness.exchange("いる？").await;
    assert_eq!(
        phases(&silent),
        [TurnPhase::Thinking, TurnPhase::Completed],
        "a silent answer never reports speaking"
    );
}

#[tokio::test]
async fn three_messages_in_a_row_all_land_in_order() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["うん。"]),
        Step::Text(vec!["そうだね。"]),
        Step::Text(vec!["まだ話すよ。"]),
    ]));
    let mut harness = Harness::start(provider).await;

    harness.send("いち").await;
    harness.send("に").await;
    harness.send("さん").await;
    until("the companion settles", || async {
        let history = harness.history().await;
        let quiet = harness.kernel.subscribe().active_turns.is_empty();
        let said = history
            .iter()
            .filter(|message| message.speaker_kind == SpeakerKind::User)
            .count();
        let answered =
            history.last().map(|message| message.speaker_kind) == Some(SpeakerKind::Companion);
        (quiet && said == 3 && answered).then_some(())
    })
    .await;

    let history = harness.history().await;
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
async fn two_companions_in_one_room_rotate_one_speaker_and_both_witness() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Text(vec!["うん。"]),
        Step::Text(vec!["そうだね。"]),
        Step::Text(vec!["まだ話すよ。"]),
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

    harness.exchange("みんな元気？").await;
    harness.exchange("もう一回").await;
    harness.exchange("mio、おはよう").await;
    until("both companions settle", || async {
        (harness.kernel.subscribe().active_turns.is_empty() && harness.texts().await.len() == 6)
            .then_some(())
    })
    .await;

    let history = harness.history().await;
    let speakers: Vec<CompanionId> = history
        .iter()
        .filter(|message| message.speaker_kind == SpeakerKind::Companion)
        .filter_map(|message| message.companion_id.clone())
        .collect();
    assert_eq!(speakers.len(), 3, "one reply per utterance");
    assert_ne!(
        speakers[0], speakers[1],
        "round-robin rotates across co-present companions"
    );
    assert_eq!(
        speakers[2],
        CompanionId::from("mio"),
        "a named mention routes straight to that companion"
    );
    assert!(
        history
            .iter()
            .all(|message| message.witness_companion_ids.len() == 2),
        "both companions witness the shared conversation"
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
    let mut news = typed("q-1", "予定の時間です");
    news.kind = ene_domain::safety::StimulusKind::ScheduleDue;
    news.urgency = Urgency::Queue;
    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), news)
        .await
        .expect("the news is accepted");

    // The person speaks again, cutting the reply off.
    harness.send("ちょっと待って").await;
    cut_off.extend(harness.turn_events().await);
    assert_eq!(phase(&cut_off), TurnPhase::Stopped);
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Completed);
    assert_eq!(
        phase(&harness.turn_events().await),
        TurnPhase::Completed,
        "the waiting news then gets its own turn"
    );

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
        carried, 2,
        "the news is the very next turn after the person's"
    );
    assert_eq!(
        harness.texts().await,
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
    let hook = Arc::new(FakePlugin::hook("a.guard").hearing(&[HookEvent::OnStimulus]));
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Hang(vec!["うん。"])]),
    );
    let mut harness = Harness::start_with(vec![provider, hook.clone()]).await;
    eprintln!("STARTED");
    let gates = Gates::new();
    hook.hold(Held::Stimulus, &gates);

    let utterance_id = UtteranceId::new_uuid();
    let submitting = {
        let kernel = harness.kernel.clone();
        let stimulus = ene_domain::safety::Stimulus {
            id: utterance_id.to_string(),
            ..typed("", "やあ")
        };
        tokio::spawn(async move {
            kernel
                .submit_stimulus(&ClientId::from(CLIENT), stimulus)
                .await
        })
    };
    eprintln!("SPAWNED");
    gates.wait_started().await;
    eprintln!("HOOK RAN");
    // The words are stored before the hooks run, so they can be stopped while
    // the hook is still thinking.
    harness
        .kernel
        .stop_utterance(&utterance_id)
        .await
        .expect("the words are stored");
    gates.proceed().await;
    hook.release(Held::Stimulus);
    assert!(
        submitting
            .await
            .expect("the submit finished")
            .expect("the words are accepted"),
        "a companion took the words up"
    );

    let frames = harness.turn_events().await;

    assert_eq!(
        phase(&frames),
        TurnPhase::Stopped,
        "the stop was not lost while the hooks ran"
    );
    assert_eq!(
        harness
            .history()
            .await
            .iter()
            .filter(|message| message.speaker_kind == SpeakerKind::User)
            .count(),
        1,
        "the person's words are kept once"
    );
}

#[tokio::test]
async fn a_reply_that_answers_news_names_no_utterance() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider).await;
    harness.exchange("やあ").await;
    let mut news = typed("q-1", "予定の時間です");
    news.kind = ene_domain::safety::StimulusKind::ScheduleDue;
    news.urgency = Urgency::Queue;

    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), news)
        .await
        .expect("the news is accepted");
    let events = harness.turn_events().await;

    let reply = messages(&events).pop().expect("the companion answered");
    assert_eq!(
        (reply.origin_utterance_id, reply.origin_client_id),
        (None, None),
        "the reply names no utterance and no device, because the news is not the person's words"
    );
    let first = harness
        .history()
        .await
        .into_iter()
        .find(|message| message.speaker_kind == SpeakerKind::Companion && message.text == "うん。")
        .expect("the first reply");
    assert!(
        first.origin_utterance_id.is_some(),
        "the reply to the person's words does name them"
    );
}
