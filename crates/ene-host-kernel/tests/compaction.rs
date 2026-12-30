//! What each plugin is handed of a compaction: its own durable cursor, chunks of
//! its own, and a range that survives a hook which failed.
//!
//! The tests drive the real kernel and read only what a plugin was shown and
//! what the store kept, so a cursor that moves over work nobody did fails here.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use ene_domain::id::{CompanionId, MessageId};
use ene_plugin_abi::{descriptor::HookEvent, hooks::OnCompactInput, model::ProviderErrorKind};
use ene_store::CoreStore;
use std::sync::Arc;
use support::*;

/// Grows the timeline by `count` messages the person said, keeping their ids in
/// the order the timeline holds them.
async fn grow(store: &CoreStore, history: &mut Vec<MessageId>, count: usize, text: &str) {
    for _ in 0..count {
        let index = history.len();
        history.push(said(store, &format!("{text} {index}")).await);
    }
}

/// Fails one turn with a context overflow, which folds the history now instead
/// of waiting for the soft thresholds.
async fn overflow(harness: &mut Harness, provider: &FakePlugin) {
    provider.push_script(vec![Step::FailWith(ProviderErrorKind::ContextOverflow)]);
    harness.exchange("やあ").await;
}

/// Talks on and overflows until every one of `plugins` was handed a second
/// chunk: a compaction that finds the last fold still finishing starts no other
/// and leaves the rest to the next one, which needs something new to fold.
async fn overflow_again(
    harness: &mut Harness,
    provider: &FakePlugin,
    history: &mut Vec<MessageId>,
    plugins: &[&FakePlugin],
) {
    for _ in 0..100 {
        grow(&harness.store, history, 12, "もっと話す").await;
        overflow(harness, provider).await;
        if plugins.iter().all(|plugin| plugin.compacts().len() > 1) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Every message id of every chunk, in the order the plugin was handed them.
fn folded_ids(chunks: &[OnCompactInput]) -> Vec<MessageId> {
    chunks
        .iter()
        .flat_map(|chunk| chunk.messages.iter().map(|message| message.id.clone()))
        .collect()
}

/// Waits until one plugin has been handed at least `at_least` chunks.
async fn compacted(plugin: &FakePlugin, at_least: usize) -> Vec<OnCompactInput> {
    let what = format!("{at_least} chunks reach the plugin");
    until(&what, || async {
        let seen = plugin.compacts();
        (seen.len() >= at_least).then_some(seen)
    })
    .await
}

/// The seq the test companion's summary covers up to.
async fn covered(harness: &Harness) -> Option<i64> {
    harness
        .summary()
        .await
        .map(|summary| summary.up_to_message_seq)
}

#[tokio::test]
async fn an_overflow_folds_the_history_and_a_turn_that_only_failed_does_not() {
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    // Far below the twenty-four messages or six thousand characters that start a
    // compaction on their own.
    for index in 0..10 {
        said(&harness.store, &format!("古い話 {index}")).await;
    }

    // A turn that fails without overflowing costs the companion no summary.
    provider.push_script(vec![Step::Fail("the model fell over")]);
    harness.exchange("やあ").await;
    assert!(
        harness.summary().await.is_none(),
        "nothing was folded, so nothing covers this history"
    );

    // A turn that overflows folds the older messages now.
    overflow(&mut harness, &provider).await;
    let chunks = compacted(&memory, 1).await;

    assert!(
        chunks[0].messages.len() >= 2,
        "the older messages were folded: {:?}",
        chunks[0].messages.len()
    );
    until("the summary lands", || async { covered(&harness).await }).await;
}
#[tokio::test]
async fn a_long_range_arrives_past_one_page_once_and_in_order() {
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    // More than the two hundred messages one page holds.
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 260, "長い話").await;

    overflow(&mut harness, &provider).await;
    let folded = folded_ids(&compacted(&memory, 1).await);

    assert!(
        folded.len() > 200,
        "the range past the first page arrived: {}",
        folded.len()
    );
    assert_eq!(
        folded,
        history[..folded.len()].to_vec(),
        "every message of the range arrives once, in order"
    );
}

#[tokio::test]
async fn one_range_arrives_in_chunks_of_about_six_thousand_characters() {
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let long = "あ".repeat(1_000);
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, &long).await;

    overflow(&mut harness, &provider).await;
    let chunks = compacted(&memory, 3).await;

    for chunk in &chunks {
        let characters: usize = chunk
            .messages
            .iter()
            .map(|message| message.text.chars().count())
            .sum();
        assert!(
            characters <= 6_000 || chunk.messages.len() == 1,
            "a chunk is about 6 000 characters: {characters}"
        );
    }
    let folded = folded_ids(&chunks);
    let unique: std::collections::BTreeSet<MessageId> = folded.iter().cloned().collect();
    assert_eq!(unique.len(), folded.len(), "no message is folded twice");
    assert_eq!(folded, history[..folded.len()].to_vec(), "in order");
}

#[tokio::test]
async fn each_plugin_carries_its_own_cursor() {
    let stuck = Arc::new(
        FakePlugin::hook("a.stuck")
            .hearing(&[HookEvent::OnCompact])
            .priority(100)
            .answering(Answers::default().all_failing()),
    );
    let moving = Arc::new(
        FakePlugin::hook("b.moving")
            .hearing(&[HookEvent::OnCompact])
            .priority(200),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness =
        Harness::start_with(vec![provider.clone(), stuck.clone(), moving.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;
    grow(&harness.store, &mut history, 12, "続きの話").await;

    overflow(&mut harness, &provider).await;
    let stuck_first = compacted(&stuck, 1).await;
    let moving_first = compacted(&moving, 1).await;
    assert_eq!(
        stuck_first[0].start_message_id, moving_first[0].start_message_id,
        "both plugins start at the beginning of the same range"
    );

    overflow_again(&mut harness, &provider, &mut history, &[&stuck, &moving]).await;
    let stuck_next = compacted(&stuck, 2).await;
    let moving_next = compacted(&moving, 2).await;

    assert_eq!(
        stuck_next[1].messages[0].id, stuck_first[0].messages[0].id,
        "the plugin that keeps failing is handed its range again"
    );
    assert_eq!(
        stuck_next[1].start_message_id, stuck_first[0].start_message_id,
        "from its first message"
    );
    assert_ne!(
        moving_next[1].messages[0].id, moving_first[0].messages[0].id,
        "the plugin that answered carries on past what it folded"
    );
}

#[tokio::test]
async fn a_lost_summary_does_not_re_offer_what_a_plugin_finished() {
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake").refusing_summaries());
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;
    grow(&harness.store, &mut history, 12, "続きの話").await;

    overflow(&mut harness, &provider).await;
    let first = compacted(&memory, 1).await;
    assert!(
        harness.summary().await.is_none(),
        "the core summary never committed, so nothing covers this history"
    );

    overflow_again(&mut harness, &provider, &mut history, &[&memory]).await;
    let next = compacted(&memory, 2).await;

    let last_of_first = first[0]
        .messages
        .last()
        .expect("the first chunk has messages")
        .id
        .clone();
    let position = history
        .iter()
        .position(|id| *id == last_of_first)
        .expect("the folded messages came from the timeline");
    assert_eq!(
        next[1].messages[0].id,
        history[position + 1],
        "the plugin carries on from what it finished, though no summary covers any of it"
    );
}

#[tokio::test]
async fn what_the_summary_covers_is_never_folded_or_read_again() {
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    harness.small_context().await;
    // Twelve exchanges give twenty-four messages, past the soft threshold.
    for index in 0..12 {
        harness.exchange(&format!("message {index}")).await;
    }
    let first = until("the summary lands", || async { harness.summary().await }).await;
    let folded = folded_ids(&compacted(&memory, 1).await);
    let timeline: Vec<MessageId> = harness
        .history()
        .await
        .iter()
        .map(|message| message.id.clone())
        .collect();
    assert_eq!(
        folded,
        timeline[..folded.len()].to_vec(),
        "each message is folded once, in order"
    );
    assert_eq!(
        Some(&first.up_to_message_id),
        folded.last(),
        "the summary covers up to the last message a plugin was handed"
    );
    assert_eq!(memory.compacts().len(), 1, "one compaction ran");

    // Two more exchanges put four fresh messages behind the summary: far below
    // the threshold, so nothing already summarised may be folded again.
    harness.exchange("もっと話すよ").await;
    harness.exchange("まだ話すよ").await;
    let again = until("the second summary settles", || async {
        harness.summary().await
    })
    .await;
    assert_eq!(
        again.up_to_message_seq, first.up_to_message_seq,
        "the summary stops at what it already covers instead of folding the history again"
    );
    assert_eq!(
        memory.compacts().len(),
        1,
        "no second compaction re-sends the covered messages to on_compact"
    );
    let sent = provider.requests().pop().expect("the last call");
    let read = message_text(sent.messages.last().expect("the input"));
    assert!(
        !read.contains("message 3"),
        "a covered message is not read raw again: {read}"
    );
    assert_eq!(
        read.matches("まだ話すよ").count(),
        1,
        "the person's own words are asked once: {read}"
    );
}

#[tokio::test]
async fn a_slow_fold_holds_neither_the_summary_nor_a_later_overflow() {
    let gates = Gates::new();
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    memory.hold(Held::Compact, &gates);
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;
    overflow(&mut harness, &provider).await;
    gates.wait_started().await;

    // The plugin is still working through its range, and the summary is written
    // behind it.
    let first = until("the summary lands behind the slow fold", || async {
        covered(&harness).await
    })
    .await;
    assert_eq!(
        memory.compacts().len(),
        1,
        "one chunk was offered and is still in flight"
    );

    // A later overflow is compacted while the plugin still holds its chunk.
    let mut history_more = history.clone();
    grow(&harness.store, &mut history_more, 30, "続きの話").await;
    provider.push_script(vec![Step::FailWith(ProviderErrorKind::ContextOverflow)]);
    harness.send("やあ").await;
    until("the later overflow is compacted", || async {
        (covered(&harness).await > Some(first)).then_some(())
    })
    .await;
    assert_eq!(
        memory.compacts().len(),
        1,
        "the plugin is not folding twice at once"
    );

    // What the second range added is not lost to the plugin.
    memory.release(Held::Compact);
    gates.proceed().await;
    harness.turn_events().await;
    overflow_again(&mut harness, &provider, &mut history_more, &[&memory]).await;
    let mut folded = folded_ids(&compacted(&memory, 2).await);
    // The words of an overflowed turn are in the timeline until the turn takes
    // them back, so a range read in between holds them too.
    folded.retain(|id| history_more.contains(id));
    assert_eq!(
        folded[..],
        history_more[..folded.len()],
        "in order, once each"
    );
    assert!(
        folded.len() > 50,
        "the second range was folded too: {}",
        folded.len()
    );
}

#[tokio::test]
async fn a_large_context_window_does_not_compact_after_short_messages() {
    let memory = Arc::new(FakePlugin::hook("a.memory").hearing(&[HookEvent::OnCompact]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider, memory.clone()]).await;
    let mut large = assignment("language", "test-model");
    large
        .settings
        .insert("context_length".to_owned(), serde_json::json!(128_000));
    harness.save_assignments(vec![large]).await;

    for index in 0..12 {
        harness.exchange(&format!("short {index}")).await;
    }

    assert!(
        memory.compacts().is_empty(),
        "a 128k model must not compact after twenty-four short messages"
    );
}

#[tokio::test]
async fn a_turn_the_summary_covers_leaves_nothing_behind_for_the_next_one() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let companion = CompanionId::from(COMPANION);
    let mut ids = Vec::new();
    for index in 0..6 {
        ids.push(said(&harness.store, &format!("古い話 {index}")).await);
    }
    let seq = harness
        .store
        .message_seq(&ids[3])
        .await
        .expect("read")
        .expect("saved");
    harness
        .store
        .save_summary(&ene_store::timeline::SummaryRecord {
            companion_id: companion,
            up_to_message_id: ids[3].clone(),
            up_to_message_seq: seq,
            summary_text: "古い話をした".to_owned(),
            updated_at: "2026-01-02T00:00:00Z".to_owned(),
        })
        .await
        .expect("saved");

    for index in 0..3 {
        harness.exchange(&format!("新しい話 {index}")).await;
        let read = asked(&provider.requests().pop().expect("the dialogue call"));
        assert!(
            !read.contains("古い話 3"),
            "turn {index} never reads a covered message raw again: {read}"
        );
        for expected in ["古い話 4", "古い話 5"] {
            assert_eq!(
                read.matches(expected).count(),
                1,
                "turn {index} reads {expected} once: {read}"
            );
        }
    }
}
