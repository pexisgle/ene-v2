//! The `cascade` dialogue end to end: streaming, the internal tools, erasure,
//! failure retraction, the optional QuickReply and the compaction epoch guard.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use ene_domain::{
    expression::ExpressionKind,
    id::{ClientId, CompanionId},
};
use ene_host_kernel::{DeltaPhase, TurnPhase};
use ene_plugin_abi::model::ChatRole;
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
        delta_text(&events, DeltaPhase::Main),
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
    assert_eq!(stored[0].speaker_name, "エネ");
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
                .any(|message| message.role == ChatRole::Tool)
        })
        .expect("the tool result went back to the model");
    let tool_text = with_result
        .messages
        .iter()
        .filter(|message| message.role == ChatRole::Tool)
        .map(|message| message.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tool_text.contains("こんにちは！"),
        "the search found the stored reply: {tool_text}"
    );
    assert_eq!(
        delta_text(&events, DeltaPhase::Main),
        "さっき「こんにちは！」って言ったよ"
    );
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
    assert!(
        failure.reason.contains("the model fell over"),
        "{failure:?}"
    );
    assert_eq!(failure.retracted_text.as_deref(), Some("これを調べて"));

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
            .with_script(vec![Step::Text(vec!["[[expr:happy]]", "<silent/>"])]),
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
async fn the_quick_reply_runs_only_once_its_slot_is_assigned() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let mut harness = Harness::start(provider.clone()).await;

    let events = harness.exchange("やあ").await;
    assert!(
        !phases(&events).contains(&TurnPhase::QuickReply),
        "nothing is configured, so nothing fills the silence"
    );
    assert_eq!(provider.requests().len(), 1);

    harness
        .kernel
        .put_model_assignments(vec![
            assignment("language", "test-model"),
            assignment("dialogue.quick_reply", "test-model"),
        ])
        .await
        .expect("the quick reply slot is assigned");
    provider.push_script(vec![
        Step::Text(vec!["ちょっと見てみるね"]),
        Step::Text(vec!["本題です"]),
    ]);

    let events = harness.exchange("調べて").await;
    assert!(phases(&events).contains(&TurnPhase::QuickReply));
    assert_eq!(
        delta_text(&events, DeltaPhase::QuickReply),
        "ちょっと見てみるね"
    );
    assert_eq!(delta_text(&events, DeltaPhase::Main), "本題です");
    let stored = messages(&events);
    assert_eq!(stored[0].text, "ちょっと見てみるね本題です");
    let handoff = provider
        .requests()
        .pop()
        .expect("the main call followed the quick reply");
    assert!(
        handoff
            .messages
            .iter()
            .any(|message| message.role == ChatRole::System && message.text.contains("本回答")),
        "the handoff note reaches the main call's dynamic tail"
    );
}

#[tokio::test]
async fn a_forgotten_message_discards_the_summary_it_was_part_of() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.set_gates(gates.clone());

    // Twelve exchanges give twenty-four messages, past the soft threshold.
    for index in 0..12 {
        harness.exchange(&format!("message {index}")).await;
    }
    // The background compaction is now held inside its model call.
    tokio::time::timeout(Duration::from_secs(20), gates.wait_started())
        .await
        .expect("a compaction started behind the conversation");

    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 60)
        .await
        .expect("history");
    let forgotten: Vec<_> = page
        .messages
        .iter()
        .take(2)
        .map(|message| message.id.clone())
        .collect();
    harness
        .store
        .forget_messages(
            &CompanionId::from(COMPANION),
            &forgotten,
            "2026-01-01T00:00:00Z",
        )
        .await
        .expect("the person forgot two messages");

    gates.proceed().await;
    // Let the discarded summary settle.
    for _ in 0..40 {
        if harness
            .store
            .get_summary(&CompanionId::from(COMPANION))
            .await
            .expect("summary")
            .is_none()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(
        harness
            .store
            .get_summary(&CompanionId::from(COMPANION))
            .await
            .expect("summary")
            .is_none(),
        "a summary computed over forgotten messages is never committed"
    );
}

#[tokio::test]
async fn a_reconnecting_client_resumes_from_its_sequence() {
    let provider =
        Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![Step::Text(vec!["はい"])]));
    let mut harness = Harness::start(provider).await;
    let events = harness.exchange("やあ").await;
    assert!(!events.is_empty());
    assert_eq!(
        harness
            .kernel
            .connect_client(node_hello("sensor"))
            .await
            .expect("a node connects")
            .len(),
        0
    );

    let resumed = harness.kernel.resume_or_snapshot("test-session", 0);
    assert!(
        matches!(
            resumed,
            ene_host_kernel::EventResume::Snapshot { ref session_id }
                if session_id != "test-session"
        ) || matches!(resumed, ene_host_kernel::EventResume::Resumed(_)),
        "a resume either replays or asks for a snapshot: {resumed:?}"
    );
}

#[tokio::test]
async fn a_node_only_client_cannot_speak() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let harness = Harness::start(provider).await;
    harness
        .kernel
        .connect_client(node_hello("sensor"))
        .await
        .expect("the node connects");

    let stimulus = ene_domain::safety::Stimulus {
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
    assert_eq!(refusal.reason, ene_domain::types::ErrorReason::Forbidden);
}
