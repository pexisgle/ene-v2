//! The `cascade` dialogue end to end: streaming, the reply ceiling, the head's
//! own tools, the recorded turn steps and the failures that take a message back.

mod support;

use ene_domain::{
    expression::ExpressionKind,
    id::{ClientId, CompanionId, TurnId, UtteranceId},
    types::{ErrorReason, Urgency},
};
use ene_plugin_abi::{
    descriptor::HookEvent,
    hooks::PromptContribution,
    model::{AssistantContent, AssistantMessage, Message, ToolChoice},
};
use ene_protocol::{
    control::{ServerControlMessage, TurnPhase, TurnStatePayload},
    http::PutHostSettingsRequest,
};
use ene_store::turns::{NewTurn, TurnMessage, TurnStepKind};
use serde_json::json;
use std::sync::Arc;
use support::*;

#[tokio::test]
async fn a_tagged_reply_is_split_and_stored() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Text(vec!["[[expr:happy]]", "こんにちは！"])]),
    );
    let mut harness = Harness::start(provider).await;

    let events = harness.exchange("やあ").await;

    assert_eq!(
        delta_text(&events),
        "こんにちは！",
        "the tag stays off the wire"
    );
    let seen = expressions(&events);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(
        (seen[0].kind, seen[0].name.as_str()),
        (ExpressionKind::Expr, "happy")
    );
    assert_eq!(phase(&events), TurnPhase::Completed);
    let stored = messages(&events);
    assert_eq!(stored.len(), 1, "the reply is saved once");
    assert_eq!(stored[0].speaker_name.as_deref(), Some("エネ"));
    assert_eq!(
        stored[0].witness_companion_ids,
        vec![CompanionId::from(COMPANION)]
    );

    assert_eq!(harness.texts().await, ["やあ", "こんにちは！"]);
    let usage = harness.kernel.query_usage(None, None).await.expect("usage");
    assert_eq!((usage.len(), usage[0].input_tokens), (1, 21));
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

    let with_result = provider
        .requests()
        .into_iter()
        .find(|request| {
            request
                .messages
                .iter()
                .any(|message| message_role(message) == "tool")
        })
        .expect("the tool result went back to the model");
    let found = tool_result_text(&provider);
    assert!(
        found.contains("こんにちは！"),
        "the search found the stored reply: {found}"
    );
    assert_eq!(with_result.model, "test-model");
    assert_eq!(delta_text(&events), "さっき「こんにちは！」って言ったよ");
}

#[tokio::test]
async fn a_silent_reaction_shows_its_body_and_saves_nothing() {
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Text(vec!["[[expr:happy]]", "[[silent]]"])]),
    );
    let mut harness = Harness::start(provider).await;

    let events = harness.exchange("（そっと触る）").await;

    let (ended, failure) = ending(&events);
    assert_eq!(ended, TurnPhase::Completed, "silence is not a failure");
    assert!(failure.is_none(), "{failure:?}");
    assert_eq!(delta_text(&events), "", "nothing was shown as words");
    assert_eq!(expressions(&events).len(), 1, "but its body still shows it");
    assert!(messages(&events).is_empty(), "a silent nod says nothing");
    assert_eq!(harness.texts().await, ["（そっと触る）"]);
}

#[tokio::test]
async fn a_failed_turn_says_why_and_gives_the_message_back() {
    let fall = Step::Fail("the model fell over");
    let calls: Vec<Step> = (0..9)
        .map(|_| Step::Tool {
            name: "session_search",
            arguments: json!({ "query": "なにか" }),
        })
        .collect();
    let cases: Vec<(&str, Vec<Step>, Option<ErrorReason>)> = vec![
        (
            "a model that fell over",
            vec![fall],
            Some(ErrorReason::Unavailable),
        ),
        (
            "a model that hit the output limit",
            vec![Step::OutOfTokens],
            Some(ErrorReason::Unavailable),
        ),
        (
            "a rejected key",
            vec![Step::FailWith(
                ene_plugin_abi::model::ProviderErrorKind::Auth,
            )],
            Some(ErrorReason::ProviderAuth),
        ),
        ("a head that only ever called tools", calls, None),
    ];
    for (case, script, reason) in cases {
        let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(script));
        let mut harness = Harness::start(provider).await;

        let events = harness.exchange("これを調べて").await;

        let (ended, failure) = ending(&events);
        let failure = failure.unwrap_or_else(|| panic!("{case}: a failure says why"));
        assert_eq!(ended, TurnPhase::Failed, "{case}");
        if let Some(reason) = reason {
            assert_eq!(failure.reason, reason, "{case}: {failure:?}");
        }
        assert_eq!(
            failure.retracted_text.as_deref(),
            Some("これを調べて"),
            "{case}: the unanswered message goes back so the person can resend it"
        );
        assert!(
            harness.texts().await.is_empty(),
            "{case}: the message is taken back everywhere"
        );
    }
}

#[tokio::test]
async fn a_message_is_taken_back_only_while_it_is_the_unanswered_trailing_one() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Fail("the model fell over"),
        Step::Fail("no answer"),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("これを調べて").await;
    gates.wait_started().await;
    // Another message lands after the person's, so theirs is no longer the
    // trailing one and the history behind it is never rewritten.
    said(&harness.store, "先に話しておくね").await;
    gates.proceed().await;

    let events = harness.turn_events().await;
    assert_eq!(phase(&events), TurnPhase::Failed);
    assert_eq!(
        ending(&events)
            .1
            .expect("a failure says why")
            .retracted_text,
        None,
        "a message that is not trailing is left in place"
    );
    assert_eq!(harness.texts().await, ["これを調べて", "先に話しておくね"]);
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

    let retry = asked(&provider.requests().pop().expect("the retry was sent"));
    assert!(!retry.contains("これは調べて"), "{retry}");
    assert!(retry.contains("もう一度"), "{retry}");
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

    let turns = harness.turns().await;
    let (turn, steps) = &turns[0];
    assert_eq!(
        (
            turn.cause_kind.as_str(),
            turn.state.as_str(),
            turn.ended_at.is_some()
        ),
        ("user.text", "completed", true)
    );
    assert_eq!(turn.cause_text.as_deref(), Some("やあ"));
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
        [0, 1, 2, 3]
    );

    // The input step is the person's own message and nothing else: the dynamic
    // tail of the turn is never baked into the record.
    let sent: Message = serde_json::from_str(&steps[0].parts_json).expect("a message");
    assert_eq!(message_role(&sent), "user");
    assert!(message_text(&sent).contains("やあ"), "{sent:?}");
    assert!(!message_text(&sent).contains("現在の日時"), "{sent:?}");
    assert_eq!(
        (steps[0].connection_id.as_ref(), steps[0].model.as_deref()),
        (None, None)
    );
    let first: AssistantMessage =
        serde_json::from_str(&steps[1].parts_json).expect("an assistant message");
    assert_eq!(
        first
            .tool_calls()
            .map(|call| call.function.name.to_string())
            .collect::<Vec<_>>(),
        ["session_search"],
        "the model's own tool call is kept as it was returned"
    );
    assert_eq!(steps[3].model.as_deref(), Some("test-model"));
}

#[tokio::test]
async fn a_recorded_answer_is_replayed_exactly_as_the_provider_produced_it() {
    let answer: AssistantMessage = serde_json::from_value(json!({
        "role": "assistant",
        "content": [
            {
                "type": "reasoning",
                "text": "まず落ち着こう",
                "native": {
                    "item": { "type": "reasoning", "signature": "sig-9" },
                    "fingerprint": "f-1",
                    "edited": false
                }
            },
            { "type": "text", "text": "おはよう！" }
        ],
        "origin": { "api": "openai.chat", "provider": "fake", "model": "test-model" }
    }))
    .expect("the fixture reads as an answer");
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake")
            .with_script(vec![Step::Answer(answer.clone()), Step::Text(vec!["うん"])]),
    );
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("おはよう").await;
    harness.exchange("それで？").await;

    let replayed = provider
        .requests()
        .pop()
        .expect("the second turn was sent")
        .messages
        .into_iter()
        .find_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .expect("the answer of the earlier turn is replayed");
    assert_eq!(replayed, answer, "origin and signature included");

    let stored = harness
        .turns()
        .await
        .iter()
        .flat_map(|(_, steps)| steps.iter())
        .filter(|step| step.kind == TurnStepKind::Response)
        .filter_map(|step| serde_json::from_str::<AssistantMessage>(&step.parts_json).ok())
        .find(|assistant| assistant.tool_calls().next().is_none())
        .expect("the answer was recorded");
    assert_eq!(stored, answer, "the record keeps the provider's own turn");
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

    let replayed = provider
        .requests()
        .pop()
        .expect("the switch was sent")
        .messages
        .into_iter()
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
async fn a_rejected_signature_is_sent_once_more_without_it() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Reasoned {
            reasoning: "あいさつを返そう",
            signature: "sig-1",
            text: "おはよう！",
        },
        // The provider refuses the replayed signature, as a real one does.
        Step::FailWith(ene_plugin_abi::model::ProviderErrorKind::UnsupportedInput),
        Step::Text(vec!["本題です"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("おはよう").await;

    let events = harness.exchange("調べて").await;

    assert_eq!(phase(&events), TurnPhase::Completed);
    assert_eq!(messages(&events)[0].text, "本題です", "the retry answers");
    let sent = provider.requests();
    let carries = |request: &ene_plugin_abi::model::LanguageRequest| {
        request.messages.iter().any(|message| match message {
            Message::Assistant(assistant) => assistant
                .content
                .iter()
                .any(|content| content.native_item().is_some()),
            _ => false,
        })
    };
    assert!(
        carries(&sent[1]),
        "the first attempt did carry the signature"
    );
    assert!(
        !carries(sent.last().expect("the retry was sent")),
        "the signature that was refused is never sent twice"
    );
}

#[tokio::test]
async fn the_tool_rounds_are_bounded_and_the_last_one_still_answers() {
    let tool = || Step::Tool {
        name: "session_search",
        arguments: json!({ "query": "やあ" }),
    };
    let mut script: Vec<Step> = (0..8).map(|_| tool()).collect();
    script.push(Step::Text(vec!["見つからなかったよ"]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(script));
    let mut harness = Harness::start(provider.clone()).await;

    let events = harness.exchange("探して").await;

    assert_eq!(phase(&events), TurnPhase::Completed);
    assert_eq!(delta_text(&events), "見つからなかったよ");
    let requests = provider.requests();
    assert_eq!(requests.len(), 9, "the round limit is bounded");
    assert_eq!(requests[0].tool_choice, ToolChoice::Auto);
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
async fn each_tool_round_repeats_only_its_own_words() {
    let say = |text| Step::SayAndTool {
        text,
        name: "session_search",
        arguments: json!({ "query": "なにか" }),
    };
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        say("見てみるね。"),
        say("もう少し。"),
        Step::Text(vec!["なかったよ"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;

    let events = harness.exchange("探して").await;

    let last = provider.requests().pop().expect("the last call");
    let said: Vec<String> = last
        .messages
        .iter()
        .filter(|message| message_role(message) == "assistant")
        .map(message_text)
        .collect();
    assert_eq!(
        said,
        ["見てみるね。", "もう少し。"],
        "each round says its own part once"
    );
    assert_eq!(
        messages(&events)[0].text,
        "見てみるね。もう少し。なかったよ"
    );
}

#[tokio::test]
async fn a_tool_call_the_head_never_ran_is_not_replayed() {
    // Eight rounds of one tool, then a call on the round that may not use tools:
    // that last call is recorded with no result behind it.
    let mut script: Vec<Step> = (0..8)
        .map(|_| Step::Tool {
            name: "session_search",
            arguments: json!({ "query": "やあ" }),
        })
        .collect();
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
        !asked(&next).contains("never_run"),
        "a call the head never ran is left out of the replay, or the provider refuses the turn"
    );
}

#[tokio::test]
async fn a_client_that_subscribes_mid_reply_gets_the_text_so_far_and_the_rest() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::SayAndTool {
            text: "途中まで",
            name: "session_search",
            arguments: json!({}),
        },
        Step::Text(vec!["のこり"]),
    ]));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold(Held::Dialogue, &gates);
    harness.send("やあ").await;
    gates.wait_started().await;
    gates.proceed().await;
    gates.wait_started().await; // the model is asked again after the tool

    let subscription = harness.kernel.subscribe();
    assert_eq!(subscription.active_turns.len(), 1, "the turn is running");
    let so_far = subscription.active_turns[0].buffered_text.clone();
    assert_eq!(so_far, "途中まで", "the snapshot carries what was said");

    let mut frames = subscription.frames;
    gates.proceed().await;
    let mut events = Vec::new();
    while let Ok(frame) = frames.recv().await {
        let done = matches!(
            frame.message,
            ServerControlMessage::TurnState(TurnStatePayload {
                phase: TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped,
                ..
            })
        );
        events.push(frame);
        if done {
            break;
        }
    }
    let reply = messages(&events).pop().expect("the reply was saved");
    assert_eq!(
        so_far + &delta_text(&events),
        reply.text,
        "the snapshot plus the deltas after it is the whole reply"
    );
}

#[tokio::test]
async fn three_messages_in_a_row_all_land_in_the_prompt_once_and_in_order() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("おはよう").await;

    provider.hold(Held::Dialogue, &gates);
    harness.send("一つめ").await;
    gates.wait_started().await;
    // Two more arrive while the first is still being answered.
    harness.send("二つめ").await;
    harness.send("三つめ").await;
    provider.release(Held::Dialogue);
    gates.proceed().await;
    until("the third message is answered", || async {
        provider
            .requests()
            .iter()
            .any(|request| asked(request).contains("三つめ"))
            .then_some(())
    })
    .await;
    until("the companion is idle", || async {
        harness
            .kernel
            .subscribe()
            .active_turns
            .is_empty()
            .then_some(())
    })
    .await;
    harness.send("四つめ").await;
    until("the fourth message is asked", || async {
        provider
            .requests()
            .iter()
            .any(|request| asked(request).contains("四つめ"))
            .then_some(())
    })
    .await;

    let last = provider.requests().pop().expect("the last call");
    let last = asked(&last);
    let mut seen = 0;
    for expected in ["一つめ", "二つめ", "三つめ", "四つめ"] {
        let at = last
            .find(expected)
            .unwrap_or_else(|| panic!("{expected} is in the prompt: {last}"));
        assert!(at >= seen, "{expected} is asked once and in order: {last}");
        seen = at;
    }
}

#[tokio::test]
async fn the_persons_clock_rides_in_the_last_user_message() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .put_host_settings(PutHostSettingsRequest {
            timezone: "Asia/Tokyo".to_owned(),
            lan_direct_enabled: false,
            revision: 0,
        })
        .await
        .expect("Tokyo is an IANA timezone");

    harness.exchange("やあ").await;

    let sent = provider.requests().pop().expect("the turn was sent");
    assert!(
        !message_text(&sent.messages[0]).contains("現在の日時"),
        "the clock never enters the cached system message"
    );
    let tail = message_text(sent.messages.last().expect("the latest input"));
    assert!(
        tail.contains("+09:00") && tail.contains("Asia/Tokyo"),
        "the prompt shows the person's own clock: {tail}"
    );
}

#[tokio::test]
async fn a_plugins_dynamic_tail_never_enters_the_recorded_turn() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .hearing(&[HookEvent::BeforeTurn])
            .answering(Answers::default().contribution(PromptContribution {
                static_prefix: None,
                dynamic_tail: Some("いまは機嫌がいい".to_owned()),
            })),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory]).await;
    harness.exchange("やあ").await;
    harness.exchange("それで？").await;

    assert!(
        harness
            .turns()
            .await
            .iter()
            .flat_map(|(_, steps)| steps.iter())
            .all(|step| !step.parts_json.contains("いまは機嫌がいい")),
        "a per-turn dynamic tail stays out of the stored steps, so the past turn is replayed unchanged"
    );
    let first = asked(&provider.requests()[0]);
    assert!(
        !first
            .lines()
            .next()
            .unwrap_or_default()
            .contains("いまは機嫌がいい"),
        "the dynamic tail never enters the cached system message"
    );
    assert!(first.contains("いまは機嫌がいい"), "{first}");
}

#[tokio::test]
async fn another_companions_words_and_an_unanswered_message_reach_the_prompt_in_order() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness.exchange("みんな元気？").await;
    heard_from(&harness.store, "mio", "ぼくも元気だよ").await;
    said(&harness.store, "ついでにこれも").await;

    harness.exchange("それで？").await;

    let sent = provider.requests().pop().expect("the last call");
    let last = asked(&sent);
    let mut at = 0;
    for expected in [
        "みんな元気？",
        "ぼくも元気だよ",
        "ついでにこれも",
        "それで？",
    ] {
        let found = last
            .match_indices(expected)
            .map(|(index, _)| index)
            .find(|index| *index >= at)
            .unwrap_or_else(|| panic!("{expected} is in the prompt once and in order: {last}"));
        at = found;
    }
}

#[tokio::test]
async fn the_person_is_named_as_the_person_not_as_their_device() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    harness
        .kernel
        .update_client(ene_host_kernel::ClientHello {
            label: "書斎の PC".to_owned(),
            ..hello()
        })
        .await
        .expect("renamed");

    harness.exchange("やあ").await;
    harness.exchange("それで？").await;

    assert_eq!(
        harness.history().await[0].speaker_name,
        "ユーザー",
        "the person is named as the person, not as the device they typed on"
    );
    assert!(
        !provider
            .requests()
            .iter()
            .any(|request| asked(request).contains("書斎の PC")),
        "the device's name never reaches the model"
    );
}

#[tokio::test]
async fn a_restarted_host_closes_the_turn_it_left_open() {
    let store = ene_store::CoreStore::open_in_memory().await.expect("store");
    store
        .put_companion(0, &companion(), "2026-01-01T00:00:00Z")
        .await
        .expect("the companion exists");
    let unfinished = said(&store, "途中だった").await;
    let seq = store
        .message_seq(&unfinished)
        .await
        .expect("read")
        .expect("saved");
    store
        .create_turn(&NewTurn {
            id: TurnId::new_uuid(),
            companion_id: CompanionId::from(COMPANION),
            cause_kind: "user.text".to_owned(),
            cause_label: None,
            cause_text: Some("途中だった".to_owned()),
            utterance_id: Some(UtteranceId::new_uuid()),
            client_id: None,
            message: Some(TurnMessage {
                id: unfinished,
                seq,
            }),
            local_only: false,
            input_json: json!({ "role": "user" }).to_string(),
            state: "thinking".to_owned(),
            started_at: "2026-01-01T00:00:00Z".to_owned(),
        })
        .await
        .expect("a turn was left running");

    let settings = ene_store::SettingsStore::memory();
    ene_host_kernel::Kernel::new(
        store.clone(),
        settings.clone(),
        ene_store::credentials::SecretStore::memory(),
        registry_with(&store, &settings).await,
        None,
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
    let page = store
        .list_history(Some(&CompanionId::from(COMPANION)), None, None, 10)
        .await
        .expect("history");
    assert!(
        page.messages.is_empty(),
        "what the turn never answered goes back to the person"
    );
}

#[tokio::test]
async fn the_provider_reported_cost_reaches_the_usage_counters() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake").costing(0.0125, true));
    let mut harness = Harness::start(provider).await;
    harness.exchange("やあ").await;

    let usage = harness.kernel.query_usage(None, None).await.expect("usage");
    assert_eq!(
        usage[0].cost_usd,
        Some(0.0125),
        "the cost the provider reported is kept, not replaced with nothing"
    );
    assert!(usage[0].cost_is_estimate, "an estimate is known to be one");
}

#[tokio::test]
async fn a_turn_that_answers_news_names_the_cause_it_answered() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider).await;
    let mut news = typed("obs-cause-1", "エディタが開いた");
    news.kind = ene_domain::safety::StimulusKind::PresenceObservation;
    news.urgency = Urgency::DropIfBusy;
    news.target_companion_id = Some(CompanionId::from(COMPANION));
    news.metadata
        .insert("label".to_owned(), json!("画面の見守り"));

    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), news)
        .await
        .expect("submitted");

    let events = harness.turn_events().await;
    let live = messages(&events);
    let cause = live[0].cause.as_ref().expect("the live message carries it");
    assert_eq!(
        cause.kind,
        ene_domain::safety::StimulusKind::PresenceObservation
    );
    assert_eq!(cause.label, "画面の見守り");
    let kept = stored_payload(&harness.history().await[0]);
    assert_eq!(
        kept.cause
            .as_ref()
            .map(|cause| (cause.kind, cause.label.as_str())),
        Some((
            ene_domain::safety::StimulusKind::PresenceObservation,
            "画面の見守り"
        )),
        "the stored message carries it too"
    );
}
