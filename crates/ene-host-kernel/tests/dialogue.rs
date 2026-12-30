//! The `cascade` dialogue end to end: streaming, the internal tools, erasure, the
//! recorded turn steps, failure retraction and the erase guard behind a running
//! compaction.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use ene_domain::{
    expression::ExpressionKind,
    id::{ClientId, CompanionId, MessageId},
    types::SpeakerKind,
};
use ene_host_kernel::plugins::PluginRegistry;
use ene_plugin_abi::model::{AssistantContent, AssistantMessage, Message, ToolChoice};
use ene_protocol::control::{ServerControlMessage, TurnPhase};
use ene_store::{CoreStore, timeline::NewMessage, turns::TurnStepKind};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use support::*;

#[tokio::test]
async fn a_tagged_reply_is_split_and_stored() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Text(vec!["[[expr:happy]]", "こんにちは！"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;

    let events = harness.exchange("やあ").await;

    assert_eq!(
        delta_text(&events),
        "こんにちは！",
        "the tag never reaches what the person reads"
    );
    let seen = expressions(&events);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].kind, ExpressionKind::Expr);
    assert_eq!(seen[0].name, "happy");
    assert_eq!(ending(&events).0, TurnPhase::Completed);

    let stored = messages(&events);
    assert_eq!(stored.len(), 1, "the reply is saved once");
    assert_eq!(stored[0].text, "こんにちは！");
    assert_eq!(stored[0].speaker_name.as_deref(), Some("エネ"));
    assert_eq!(
        stored[0].witness_companion_ids,
        vec![CompanionId::from(COMPANION)]
    );

    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    let texts: Vec<&str> = page
        .messages
        .iter()
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(texts, vec!["やあ", "こんにちは！"]);

    // The usage of the turn was counted for the person to see later.
    let usage = harness.kernel.query_usage(None, None).await.expect("usage");
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].slot, "language");
    assert_eq!(usage[0].input_tokens, 21);
}

#[tokio::test]
async fn the_head_searches_its_own_timeline() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["こんにちは！"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("やあ").await;

    provider.push_script(vec![
        Step::Tool {
            name: "session_search",
            arguments: json!({ "query": "こんにちは" }),
        },
        Step::Text(vec!["さっき「こんにちは！」って言ったよ"]),
    ]);
    let events = harness.exchange("さっき何て言った？").await;

    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        3,
        "one call per exchange, plus the tool round"
    );
    let with_result = requests
        .iter()
        .find(|request| {
            request
                .messages
                .iter()
                .any(|message| message_role(message) == "tool")
        })
        .expect("the tool result went back to the model");
    let tool_text = tool_results(&with_result.messages)
        .iter()
        .flat_map(|result| result.content.clone())
        .map(|content| content.to_text("[image]"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tool_text.contains("こんにちは！"),
        "the search found the stored reply: {tool_text}"
    );
    assert_eq!(delta_text(&events), "さっき「こんにちは！」って言ったよ");
}

#[tokio::test]
async fn erasing_the_history_keeps_settings_and_usage() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["おぼえたよ"])]),
    );
    let mut harness = Harness::start(provider).await;
    harness.exchange("これは覚えておいて").await;
    let usage_before = harness.kernel.query_usage(None, None).await.expect("usage");
    assert!(!usage_before.is_empty());

    harness
        .kernel
        .erase_history(Some(&CompanionId::from(COMPANION)))
        .await
        .expect("the history is erased");

    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(page.messages.len(), 0, "the conversation is gone");
    assert_eq!(
        harness
            .kernel
            .list_companions()
            .await
            .expect("companions")
            .len(),
        1,
        "the companion itself stays"
    );
    assert_eq!(
        harness
            .kernel
            .list_connections()
            .await
            .expect("connections")
            .len(),
        1,
        "settings are kept"
    );
    assert_eq!(
        harness
            .kernel
            .list_model_assignments()
            .await
            .expect("assignments")
            .len(),
        1,
        "model assignments are kept"
    );
    assert_eq!(
        harness
            .kernel
            .query_usage(None, None)
            .await
            .expect("usage")
            .len(),
        usage_before.len(),
        "usage never contains what was said, so it is kept"
    );
}

#[tokio::test]
async fn a_turn_that_fails_before_it_speaks_retracts_the_message() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Fail("the model fell over")]),
    );
    let mut harness = Harness::start(provider).await;

    let events = harness.exchange("これを調べて").await;

    let (phase, failure) = ending(&events);
    assert_eq!(phase, TurnPhase::Failed);
    let failure = failure.expect("a failure says why");
    assert_eq!(
        failure.reason,
        ene_domain::types::ErrorReason::Unavailable,
        "{failure:?}"
    );
    assert_eq!(failure.retracted_text.as_deref(), Some("これを調べて"));

    // The sentence for the person is kept in the turn record, where a failure
    // stays readable without putting text on the wire.
    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the turn records");
    assert!(
        turns.iter().any(|(turn, _)| turn
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("the model fell over"))),
        "the turn record keeps why it failed: {turns:?}"
    );

    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(
        page.messages.len(),
        0,
        "the message nothing answered is taken back, so the person can resend it"
    );
}

#[tokio::test]
async fn a_silent_reaction_saves_nothing() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Text(vec!["[[expr:happy]]", "[[silent]]"])]),
    );
    let mut harness = Harness::start(provider).await;

    let events = harness.exchange("（そっと触る）").await;

    assert_eq!(ending(&events).0, TurnPhase::Completed);
    assert!(messages(&events).is_empty(), "a silent nod says nothing");
    assert_eq!(expressions(&events).len(), 1, "but its body still shows it");
    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(
        page.messages.len(),
        1,
        "only the person's own stimulus is recorded"
    );
}

#[tokio::test]
async fn erasing_the_history_discards_the_compaction_that_was_running() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let mut small = assignment("language", "test-model");
    small
        .settings
        .insert("context_length".to_owned(), serde_json::json!(4_096));
    harness
        .kernel
        .put_model_assignments(vec![(small, 1)])
        .await
        .expect("sets small context window");
    provider.set_gates(gates.clone());

    // Twelve exchanges give twenty-four messages, past the soft threshold.
    for index in 0..12 {
        harness.exchange(&format!("message {index}")).await;
    }
    // The background compaction is now held inside its model call.
    tokio::time::timeout(Duration::from_secs(20), gates.wait_started())
        .await
        .expect("a compaction started behind the conversation");

    harness
        .kernel
        .erase_history(Some(&CompanionId::from(COMPANION)))
        .await
        .expect("the history is erased");

    gates.proceed().await;
    // Let the discarded summary settle.
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(
        harness
            .store
            .get_summary(&CompanionId::from(COMPANION))
            .await
            .expect("summary")
            .is_none(),
        "a summary computed before the erase is never committed"
    );
    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 60)
        .await
        .expect("history");
    assert_eq!(page.messages.len(), 0, "the conversation is gone");
}

#[tokio::test]
async fn a_node_only_client_has_no_companion_to_speak_to() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start(provider).await;
    harness
        .kernel
        .connect_client(node_hello("sensor"))
        .await
        .expect("the node connects");

    let stimulus = ene_domain::safety::Stimulus {
        expires_at: None,
        id: "sensor-1".to_owned(),
        kind: ene_domain::safety::StimulusKind::UserText,
        urgency: ene_domain::types::Urgency::Queue,
        source_client_id: Some(ClientId::from("sensor")),
        target_companion_id: None,
        text: Some("こんにちは".to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: std::collections::BTreeMap::new(),
    };
    let refusal = harness
        .kernel
        .submit_stimulus(&ClientId::from("sensor"), stimulus)
        .await
        .expect_err("a node may not put words in the person's mouth");
    assert_eq!(refusal.reason, ene_domain::types::ErrorReason::NotPresent);
}

/// The message one recorded step holds, decoded the way the kernel writes it.
fn step_message(parts_json: &str) -> Message {
    serde_json::from_str(parts_json).expect("the step holds a message")
}

/// The answer one recorded step holds.
fn step_response(parts_json: &str) -> AssistantMessage {
    serde_json::from_str(parts_json).expect("the step holds an assistant message")
}

/// Every tool call of one recorded answer, by name.
fn tool_calls(assistant: &AssistantMessage) -> Vec<String> {
    assistant
        .tool_calls()
        .map(|call| call.function.name.as_str().to_owned())
        .collect()
}

/// Every text block of one recorded answer, in order.
fn assistant_texts(assistant: &AssistantMessage) -> Vec<String> {
    assistant
        .content
        .iter()
        .filter_map(|content| content.as_text().map(str::to_owned))
        .collect()
}

/// Every tool call the model was ever sent back in one request.
fn sent_tool_calls(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .flat_map(tool_calls)
        .collect()
}

#[tokio::test]
async fn a_turn_records_what_was_sent_and_what_came_back() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "session_search",
            arguments: json!({ "query": "やあ" }),
        },
        Step::Text(vec!["調べたよ"]),
    ]));
    let mut harness = Harness::start(provider).await;
    harness.exchange("やあ").await;

    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the turn was recorded");
    assert_eq!(turns.len(), 1);
    let (turn, steps) = &turns[0];
    assert_eq!(turn.cause_kind, "user.text");
    assert_eq!(turn.cause_text.as_deref(), Some("やあ"));
    assert_eq!(turn.state, "completed");
    assert!(turn.ended_at.is_some());

    let kinds: Vec<TurnStepKind> = steps.iter().map(|step| step.kind).collect();
    assert_eq!(
        kinds,
        vec![
            TurnStepKind::Input,
            TurnStepKind::Response,
            TurnStepKind::ToolResult,
            TurnStepKind::Response,
        ]
    );
    assert_eq!(
        steps.iter().map(|step| step.position).collect::<Vec<_>>(),
        vec![0, 1, 2, 3]
    );

    // The input step is the person's own message, and nothing else: the
    // dynamic tail of the turn is never baked into the record. It is written
    // with the turn, before any model is chosen.
    let sent = step_message(&steps[0].parts_json);
    assert_eq!(message_role(&sent), "user");
    assert!(message_text(&sent).contains("やあ"), "{sent:?}");
    assert!(
        !message_text(&sent).contains("現在の日時"),
        "the transient dynamic tail is not persisted: {sent:?}"
    );
    assert_eq!(steps[0].connection_id, None, "no model call made it yet");
    assert_eq!(steps[0].model, None);

    let first = step_response(&steps[1].parts_json);
    assert_eq!(
        tool_calls(&first),
        vec!["session_search".to_owned()],
        "the model's own tool call is kept as it was returned"
    );
    let result = step_message(&steps[2].parts_json);
    assert_eq!(message_role(&result), "tool");
    assert_eq!(steps[3].model.as_deref(), Some("test-model"));
}

#[tokio::test]
async fn the_next_turn_replays_the_recorded_reasoning_and_its_signature() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Reasoned {
            reasoning: "あいさつを返そう",
            signature: "sig-1",
            text: "おはよう！",
        },
        Step::Text(vec!["いい天気だね"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("おはよう").await;
    harness.exchange("今日はどう？").await;

    let second = provider.requests().pop().expect("the second turn was sent");
    let replayed = second
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant.clone()),
            _ => None,
        })
        .expect("the answer of the earlier turn is replayed");
    let reasoning = replayed
        .content
        .iter()
        .find_map(|content| match content {
            AssistantContent::Reasoning(reasoning) => Some(reasoning),
            _ => None,
        })
        .expect("the reasoning of the earlier turn is replayed");
    assert_eq!(reasoning.text, "あいさつを返そう");
    assert!(
        reasoning
            .native
            .as_ref()
            .is_some_and(|native| native.item["signature"] == json!("sig-1")),
        "the same model keeps the signature it produced: {reasoning:?}"
    );
    assert_eq!(
        assistant_texts(&replayed),
        vec!["おはよう！".to_owned()],
        "the sent prefix is replayed as it was sent"
    );
}

#[tokio::test]
async fn switching_the_model_strips_the_foreign_signature_but_keeps_the_reasoning() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Reasoned {
            reasoning: "あいさつを返そう",
            signature: "sig-1",
            text: "おはよう！",
        },
        Step::Text(vec!["こちらは別モデル"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("おはよう").await;
    harness
        .save_assignments(vec![assignment("language", "another-model")])
        .await;
    harness.exchange("今日はどう？").await;

    let switched = provider.requests().pop().expect("the switch was sent");
    let replayed = switched
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .expect("the readable reasoning still travels");
    let reasoning = replayed
        .content
        .iter()
        .find_map(|content| match content {
            AssistantContent::Reasoning(reasoning) => Some(reasoning),
            _ => None,
        })
        .expect("the reasoning is still there");
    assert_eq!(reasoning.text, "あいさつを返そう");
    assert!(
        replayed
            .content
            .iter()
            .all(|content| content.native_item().is_none()),
        "what another model produced is never handed to this one: {replayed:?}"
    );
}

#[tokio::test]
async fn the_last_tool_round_keeps_the_tools_and_only_forbids_their_use() {
    let mut script = Vec::new();
    for _ in 0..9 {
        script.push(Step::Tool {
            name: "session_search",
            arguments: json!({ "query": "やあ" }),
        });
    }
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(script));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("やあ").await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 9, "the round limit is still bounded");
    assert_eq!(
        requests[0].tool_choice,
        ToolChoice::Auto,
        "the first round lets the model choose"
    );
    let last = requests.last().expect("the last round was sent");
    assert_eq!(
        last.tool_choice,
        ToolChoice::None,
        "the head is told to answer instead of calling another tool"
    );
    assert!(
        last.tools.iter().any(|tool| tool.name == "session_search"),
        "the tool list stays in place, so the prefix cache holds"
    );
}

#[tokio::test]
async fn a_tool_call_the_head_never_ran_is_not_replayed() {
    // Eight rounds of one tool, then a ninth call on the round that may not use
    // tools: that last call is recorded with no result behind it.
    let mut script = Vec::new();
    for _ in 0..8 {
        script.push(Step::Tool {
            name: "session_search",
            arguments: json!({ "query": "やあ" }),
        });
    }
    script.push(Step::Tool {
        name: "never_run",
        arguments: json!({}),
    });
    script.push(Step::Text(vec!["おしまい"]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(script));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("やあ").await;
    harness.exchange("もう一回").await;

    let next = provider.requests().pop().expect("the next turn was sent");
    assert!(
        !sent_tool_calls(&next.messages).contains(&"never_run".to_owned()),
        "a call the head never ran is left out of the replay, or the provider refuses the turn"
    );
}

#[tokio::test]
async fn calling_a_mid_reply_companion_hands_the_turn_over_without_stopping_it() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["途中です"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());
    let utterance_id = harness.send("やあ").await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the reply started");
    harness
        .kernel
        .connect_client(phone_hello())
        .await
        .expect("the phone connects");

    let epoch = harness
        .kernel
        .call_companion(&ClientId::from("phone"), &CompanionId::from(COMPANION))
        .await
        .expect("the phone calls the companion");
    assert_eq!(epoch, 2);

    gates.proceed().await;
    let events = harness.turn_events().await;
    assert_eq!(
        ending(&events).0,
        TurnPhase::Completed,
        "the reply finishes on the new presence instead of being stopped"
    );
    assert_eq!(
        delta_text(&events),
        "途中です",
        "the reply reaches the person once"
    );

    // The handover is the frames: the new presence is told to clear the display
    // of the turn that followed it, and that turn names the utterance.
    let cleared = events
        .iter()
        .find(|frame| {
            matches!(&frame.message, ServerControlMessage::TurnDelta(delta) if delta.cleared)
        })
        .expect("the new presence is told to clear its display");
    assert_eq!(cleared.to, Some(ClientId::from("phone")));
    let ServerControlMessage::TurnDelta(delta) = &cleared.message else {
        unreachable!("the frame was a delta")
    };
    assert_eq!(
        delta.origin_utterance_id,
        Some(ene_domain::id::UtteranceId::from(utterance_id.clone())),
        "the new presence is told which utterance the reply answers"
    );
    assert!(
        events
            .iter()
            .filter(|frame| matches!(&frame.message, ServerControlMessage::TurnDelta(_)))
            .all(|frame| frame.to == Some(ClientId::from("phone"))),
        "the rest of the reply is drawn on the new presence alone"
    );
}

#[tokio::test]
async fn a_failed_turn_is_never_replayed_into_the_next_prompt() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Fail("the model fell over"),
        Step::Text(vec!["今度は答えるよ"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("これは調べて").await;
    harness.exchange("もう一度").await;

    let second = provider.requests().pop().expect("the retry was sent");
    let texts = second
        .messages
        .iter()
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !texts.contains("これは調べて"),
        "the retracted message is not brought back by a replay: {texts}"
    );
    assert!(texts.contains("もう一度"), "{texts}");
}

#[tokio::test]
async fn a_restarted_host_closes_the_turn_it_left_open() {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    store
        .put_companion(0, &companion(), "2026-01-01T00:00:00Z")
        .await
        .expect("the companion exists");
    // The person's last sentence, which the running turn never answered.
    let said = store
        .append_message(
            &NewMessage {
                id: MessageId::new_uuid(),
                speaker_kind: SpeakerKind::User,
                companion_id: None,
                speaker_name: "ユーザー".to_owned(),
                turn_id: None,
                origin_utterance_id: None,
                origin_client_id: None,
                input: None,
                text: "途中だった".to_owned(),
                attachments_json: "[]".to_owned(),
                interrupted: false,
                internal_tool_json: None,
                created_at: "2026-01-01T00:00:00Z".to_owned(),
            },
            &[CompanionId::from(COMPANION)],
        )
        .await
        .expect("a message is stored");
    let turn_id = ene_domain::id::TurnId::new_uuid();
    store
        .create_turn(&ene_store::turns::NewTurn {
            id: turn_id.clone(),
            companion_id: CompanionId::from(COMPANION),
            cause_kind: "user.text".to_owned(),
            cause_label: None,
            cause_text: Some("途中だった".to_owned()),
            utterance_id: None,
            client_id: None,
            message: Some(ene_store::turns::TurnMessage {
                id: said.id.clone(),
                seq: said.seq,
            }),
            local_only: false,
            input_json: json!({ "role": "user" }).to_string(),
            state: "thinking".to_owned(),
            started_at: "2026-01-01T00:00:00Z".to_owned(),
        })
        .await
        .expect("a turn was left running");

    let registry = Arc::new(
        PluginRegistry::load(store.clone(), ene_store::credentials::SecretStore::memory())
            .await
            .expect("plugin registry"),
    );
    ene_host_kernel::Kernel::new(
        store.clone(),
        ene_store::credentials::SecretStore::memory(),
        registry,
    )
    .await
    .expect("the host starts again");

    let turns = store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("turns");
    assert_eq!(turns[0].0.state, "failed");
    assert_eq!(
        turns[0].0.failure_reason.as_deref(),
        Some("host restarted"),
        "no turn can still be in flight after a restart"
    );
    assert!(turns[0].0.ended_at.is_some());
    let page = store
        .list_history(Some(&CompanionId::from(COMPANION)), None, None, 10)
        .await
        .expect("history");
    assert!(
        page.messages.is_empty(),
        "what the turn never answered goes back to the person: {:?}",
        page.messages
    );
}

#[tokio::test]
async fn a_failed_turn_only_takes_back_its_own_trailing_message() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Fail("the model fell over")]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());
    harness.send("これを調べて").await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the model call started");

    // Another message lands after the person's, so theirs is no longer the
    // trailing one and the history behind it is never rewritten.
    harness
        .store
        .append_message(
            &NewMessage {
                id: MessageId::new_uuid(),
                speaker_kind: SpeakerKind::Companion,
                companion_id: Some(CompanionId::from(COMPANION)),
                speaker_name: "エネ".to_owned(),
                turn_id: None,
                origin_utterance_id: None,
                origin_client_id: None,
                input: None,
                text: "先に話しておくね".to_owned(),
                attachments_json: "[]".to_owned(),
                interrupted: false,
                internal_tool_json: None,
                created_at: "2026-01-01T00:00:05Z".to_owned(),
            },
            &[CompanionId::from(COMPANION)],
        )
        .await
        .expect("a later message is stored");

    gates.proceed().await;
    let events = harness.turn_events().await;
    let (phase, failure) = ending(&events);
    assert_eq!(phase, TurnPhase::Failed);
    assert_eq!(
        failure.expect("a failure says why").retracted_text,
        None,
        "a message that is not trailing is left in place"
    );

    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(
        page.messages.len(),
        2,
        "history behind the failed turn is never rewritten"
    );
}

#[tokio::test]
async fn a_finished_turn_is_never_handed_over_again() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["おはよう"])]),
    );
    let mut harness = Harness::start(provider).await;
    harness.exchange("おはよう").await;
    harness
        .kernel
        .connect_client(phone_hello())
        .await
        .expect("the phone connects");

    // The end of a turn and its last frame are one transition, so the call that
    // follows a closed turn has nothing left to redraw.
    assert!(
        harness.kernel.subscribe().active_turns.is_empty(),
        "the finished turn left the core state with its last frame"
    );
    harness
        .kernel
        .call_companion(&ClientId::from("phone"), &CompanionId::from(COMPANION))
        .await
        .expect("the phone calls the companion");
    let deltas = harness
        .waiting()
        .iter()
        .filter(|frame| matches!(&frame.message, ServerControlMessage::TurnDelta(_)))
        .count();
    assert_eq!(
        deltas, 0,
        "a turn that already finished is never handed over, so no old text is redrawn"
    );
}

/// The summary committed for the test companion, once compaction settles.
async fn committed_summary(harness: &Harness) -> ene_store::timeline::SummaryRecord {
    for _ in 0..200 {
        let summary = harness
            .store
            .get_summary(&CompanionId::from(COMPANION))
            .await
            .expect("the summary is readable");
        if let Some(summary) = summary {
            return summary;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("a compaction never committed a summary");
}

/// How many summary calls the model was asked for.
fn summary_calls(provider: &FakePlugin) -> usize {
    provider
        .requests()
        .iter()
        .filter(|request| {
            request
                .messages
                .first()
                .is_some_and(|message| message_text(message).contains("要約にしてください"))
        })
        .count()
}

#[tokio::test]
async fn compaction_never_refolds_what_the_summary_already_covers() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let mut small = assignment("language", "test-model");
    small
        .settings
        .insert("context_length".to_owned(), serde_json::json!(4_096));
    harness
        .kernel
        .put_model_assignments(vec![(small, 1)])
        .await
        .expect("sets small context window");

    // Twelve exchanges give twenty-four messages, past the soft threshold for 4K.
    for index in 0..12 {
        harness.exchange(&format!("message {index}")).await;
    }
    let first = committed_summary(&harness).await;
    assert_eq!(summary_calls(&provider), 1, "one compaction ran");

    // Two more exchanges put four fresh messages behind the summary: far below
    // the threshold, so nothing already summarised may be folded again.
    harness.exchange("もっと話すよ").await;
    harness.exchange("まだ話すよ").await;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let again = committed_summary(&harness).await;
    assert_eq!(
        again.up_to_message_seq, first.up_to_message_seq,
        "the summary stops at what it already covers instead of folding the whole history again"
    );
    assert_eq!(
        summary_calls(&provider),
        1,
        "no second compaction re-summarises and re-sends the covered messages to on_compact"
    );
}

#[tokio::test]
async fn an_erase_while_a_turn_finishes_never_writes_the_reply() {
    let gates = Gates::new();
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["消える前の返事"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());
    harness.send("やあ").await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the reply started");

    // The erase lands while the reply is still inside the model call.
    harness.kernel.erase_history(None).await.expect("erased");

    let events = harness.turn_events().await;
    assert_eq!(
        ending(&events).0,
        TurnPhase::Stopped,
        "a reply computed before an erase is closed, not kept"
    );
    assert!(
        messages(&events).is_empty(),
        "nothing is written back into a conversation that was erased"
    );
    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(page.messages.len(), 0, "the erased history stays empty");
}

#[tokio::test]
async fn a_rejected_signature_is_sent_once_more_without_it() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Reasoned {
            reasoning: "あいさつを返そう",
            signature: "sig-1",
            text: "おはよう！",
        },
        // The provider refuses the replayed signature, as a real one does when
        // it no longer accepts what it signed.
        Step::FailWith(ene_plugin_abi::model::ProviderErrorKind::UnsupportedInput),
        Step::Text(vec!["本題です"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("おはよう").await;

    let events = harness.exchange("調べて").await;

    assert_eq!(ending(&events).0, TurnPhase::Completed);
    assert_eq!(
        messages(&events)[0].text,
        "本題です",
        "the retry still answers the person"
    );
    let answers = provider.requests();
    let retry = answers.last().expect("the retry was sent");
    assert!(
        retry
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Assistant(assistant) => Some(assistant),
                _ => None,
            })
            .all(|assistant| assistant
                .content
                .iter()
                .all(|content| content.native_item().is_none())),
        "the signature that was refused is never sent twice"
    );
    assert!(
        answers
            .iter()
            .any(|request| request.messages.iter().any(|message| {
                match message {
                    Message::Assistant(assistant) => assistant
                        .content
                        .iter()
                        .any(|content| content.native_item().is_some()),
                    _ => false,
                }
            })),
        "the first attempt did carry the signature"
    );
}

#[tokio::test]
async fn the_provider_reported_cost_reaches_the_usage_counters() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .reporting_cost(0.0125, true)
            .with_script(vec![Step::Text(vec!["はい"])]),
    );
    let mut harness = Harness::start(provider).await;
    harness.exchange("やあ").await;

    let usage = harness.kernel.query_usage(None, None).await.expect("usage");
    assert_eq!(usage.len(), 1);
    assert_eq!(
        usage[0].cost_usd,
        Some(0.0125),
        "the cost the provider reported is kept, not replaced with nothing"
    );
    assert!(
        usage[0].cost_is_estimate,
        "an estimate is still known to be one"
    );
}

#[tokio::test]
async fn the_reply_ceiling_follows_the_assignments_context_length() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;

    // No `context_length` saved: the default window gives a 4096 ceiling.
    harness.exchange("やあ").await;
    let first = provider.requests().pop().expect("the call was sent");
    assert_eq!(first.max_tokens, Some(4096));

    // A saved `context_length` of 8192 gives a quarter of it: 2048.
    let mut with_context = assignment("language", "test-model");
    with_context
        .settings
        .insert("context_length".to_owned(), json!(8192));
    harness.save_assignments(vec![with_context]).await;
    harness.exchange("またね").await;
    let second = provider.requests().pop().expect("the call was sent");
    assert_eq!(second.max_tokens, Some(2048));
}

#[tokio::test]
async fn a_turn_that_runs_out_of_tokens_before_a_word_fails_and_gives_the_text_back() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::OutOfTokens]));
    let mut harness = Harness::start(provider).await;

    let events = harness.exchange("これを調べて").await;

    let (phase, failure) = ending(&events);
    assert_eq!(phase, TurnPhase::Failed);
    let failure = failure.expect("a failure says why");
    assert_eq!(
        failure.reason,
        ene_domain::types::ErrorReason::Unavailable,
        "{failure:?}"
    );
    assert_eq!(failure.retracted_text.as_deref(), Some("これを調べて"));

    // The turn record says why, where a failure stays readable.
    let turns = harness
        .store
        .list_turns_with_steps(&CompanionId::from(COMPANION), None)
        .await
        .expect("the turn records");
    assert!(
        turns.iter().any(|(turn, _)| turn
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("output limit"))),
        "the turn record says the model ran out of tokens"
    );
}

#[tokio::test]
async fn a_deliberately_silent_answer_still_completes() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["[[silent]]"])]),
    );
    let mut harness = Harness::start(provider).await;

    let events = harness.exchange("いる？").await;

    let (phase, failure) = ending(&events);
    assert_eq!(phase, TurnPhase::Completed);
    assert!(
        failure.is_none(),
        "a silent answer is not a failure: {failure:?}"
    );
    assert!(
        delta_text(&events).is_empty(),
        "nothing was shown to the person"
    );
    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(
        page.messages.len(),
        1,
        "only the person's message is kept, no reply was saved"
    );
}
