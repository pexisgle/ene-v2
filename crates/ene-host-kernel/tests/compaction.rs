//! What each plugin is handed of a compaction: its own durable cursor, chunks
//! of its own, and a range that survives a hook which failed.
//!
//! The tests drive the real kernel and read only what a plugin was shown and
//! what the store kept, so a cursor that moves over work nobody did fails here.

#![allow(clippy::expect_used, clippy::unwrap_used)]
#![forbid(unsafe_code)]

mod support;

use ene_domain::{
    id::{CompanionId, MessageId},
    types::SpeakerKind,
};
use ene_host_kernel::clock::now_iso8601;
use ene_plugin_abi::{descriptor::HookEvent, hooks::OnCompactInput, model::ProviderErrorKind};
use ene_store::{CoreStore, timeline::NewMessage};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use support::*;

/// The `records` kind the cursor of one plugin in one timeline is kept under.
const CURSOR_KIND: &str = "compact_cursor";

/// One message the person said, written straight into the timeline so a test
/// fixes exactly what a compaction folds.
async fn said(store: &CoreStore, text: &str) -> MessageId {
    let message = NewMessage {
        id: MessageId::new_uuid(),
        speaker_kind: SpeakerKind::User,
        companion_id: None,
        speaker_name: "ユーザー".to_owned(),
        turn_id: None,
        origin_utterance_id: None,
        origin_client_id: None,
        input: None,
        text: text.to_owned(),
        attachments_json: "[]".to_owned(),
        interrupted: false,
        internal_tool_json: None,
        created_at: now_iso8601(),
    };
    store
        .append_message(&message, &[CompanionId::from(COMPANION)])
        .await
        .expect("appended")
        .id
}

/// Grows the timeline by `count` messages the person said, keeping their ids in
/// the order the timeline holds them.
async fn grow(store: &CoreStore, history: &mut Vec<MessageId>, count: usize, text: &str) {
    for _ in 0..count {
        let index = history.len();
        let id = said(store, &format!("{text} {index}")).await;
        history.push(id);
    }
}

/// Fails one turn with a context overflow, which folds the history now instead
/// of waiting for the soft thresholds. The person's own message is taken back
/// with the failed turn, so the timeline stays exactly what a test wrote.
async fn overflow(harness: &mut Harness, provider: &FakePlugin) {
    provider.push_script(vec![Step::FailWith(ProviderErrorKind::ContextOverflow)]);
    harness.exchange("やあ").await;
    // The fold runs behind the turn, so the next one may only start once it is
    // over.
    tokio::time::sleep(Duration::from_millis(150)).await;
}

/// Waits until one plugin has been handed at least `at_least` chunks, and
/// answers everything it was handed so far.
async fn compacted(plugin: &FakePlugin, at_least: usize) -> Vec<OnCompactInput> {
    for _ in 0..400 {
        let seen = plugin.seen_compacts.lock().expect("compacts").clone();
        if seen.len() >= at_least {
            return seen;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let seen = plugin.seen_compacts.lock().expect("compacts").clone();
    panic!("only {} chunks were folded, wanted {at_least}", seen.len());
}

/// Every message id of every chunk, in the order the plugin was handed them.
fn folded_ids(chunks: &[OnCompactInput]) -> Vec<MessageId> {
    chunks
        .iter()
        .flat_map(|chunk| chunk.messages.iter().map(|message| message.id.clone()))
        .collect()
}

#[tokio::test]
async fn a_chunk_a_plugin_failed_is_offered_again_at_the_next_compaction() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .registering_on(&[HookEvent::OnCompact], false, 100)
            .answering_compacts(vec![false]),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;
    grow(&harness.store, &mut history, 12, "続きの話").await;

    overflow(&mut harness, &provider).await;
    let first = compacted(&memory, 1).await;

    grow(&harness.store, &mut history, 12, "もっと話す").await;
    overflow(&mut harness, &provider).await;
    let offered = compacted(&memory, 2).await;

    assert_eq!(
        offered[1].messages[0].id, first[0].messages[0].id,
        "the chunk the plugin failed on is handed over again, from its first message"
    );
    assert_eq!(
        offered[1].start_message_id, first[0].start_message_id,
        "the range starts where the failed one did"
    );

    // The retry answered, so the cursor moved past it and what it already folded
    // is never offered again.
    grow(&harness.store, &mut history, 12, "まだ話す").await;
    overflow(&mut harness, &provider).await;
    let later = compacted(&memory, 3).await;
    assert_ne!(
        later[2].messages[0].id, first[0].messages[0].id,
        "a chunk the plugin finished is not offered a second time"
    );
}

#[tokio::test]
async fn a_lost_summary_does_not_re_offer_what_a_plugin_finished() {
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    let provider = Arc::new(FakePlugin::provider("fake", "fake").refusing_summaries());
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;
    grow(&harness.store, &mut history, 12, "続きの話").await;

    overflow(&mut harness, &provider).await;
    let first = compacted(&memory, 1).await;
    assert!(
        harness
            .store
            .get_summary(&CompanionId::from(COMPANION))
            .await
            .expect("the summary is readable")
            .is_none(),
        "the core summary never committed, so nothing covers this history"
    );

    grow(&harness.store, &mut history, 12, "もっと話す").await;
    overflow(&mut harness, &provider).await;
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
async fn a_long_range_arrives_in_several_chunks_that_hold_every_message_once() {
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    // Six thousand characters are about one chunk, so this needs several of them.
    let long = "あ".repeat(1_000);
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, &long).await;

    overflow(&mut harness, &provider).await;
    let chunks = compacted(&memory, 4).await;

    let folded = folded_ids(&chunks);
    let mut unique = folded.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique.len(),
        folded.len(),
        "no message is folded by two chunks"
    );
    assert!(
        folded.len() >= 20,
        "the whole older range arrived: {} messages",
        folded.len()
    );
    assert_eq!(
        folded,
        history[..folded.len()].to_vec(),
        "the chunks carry the range in order, one message after another"
    );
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
}

#[tokio::test]
async fn erasing_the_history_clears_the_cursor_it_left_behind() {
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;

    overflow(&mut harness, &provider).await;
    compacted(&memory, 1).await;
    assert!(
        !harness
            .store
            .list_records::<Value>(CURSOR_KIND)
            .await
            .expect("the cursors are readable")
            .is_empty(),
        "the plugin left a cursor behind"
    );

    harness
        .kernel
        .erase_history(Some(&CompanionId::from(COMPANION)))
        .await
        .expect("the history is erased");

    assert!(
        harness
            .store
            .list_records::<Value>(CURSOR_KIND)
            .await
            .expect("the cursors are readable")
            .is_empty(),
        "a cursor into an erased history is gone with it"
    );
}

#[tokio::test]
async fn two_plugins_progress_by_their_own_cursors() {
    let stuck = Arc::new(
        FakePlugin::hook("a.stuck")
            .registering_on(&[HookEvent::OnCompact], false, 100)
            .failing_hooks(),
    );
    let moving =
        Arc::new(FakePlugin::hook("b.moving").registering_on(&[HookEvent::OnCompact], false, 200));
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

    grow(&harness.store, &mut history, 12, "もっと話す").await;
    overflow(&mut harness, &provider).await;
    let stuck_next = compacted(&stuck, 2).await;
    let moving_next = compacted(&moving, 2).await;

    assert_eq!(
        stuck_next[1].messages[0].id, stuck_first[0].messages[0].id,
        "the plugin that keeps failing is handed its range again"
    );
    assert_ne!(
        moving_next[1].messages[0].id, moving_first[0].messages[0].id,
        "the plugin that answered carries on past it"
    );
}

#[tokio::test]
async fn a_range_longer_than_one_page_is_followed_to_its_end() {
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    // More than the two hundred messages one page holds.
    grow(&harness.store, &mut history, 260, "長い話").await;

    overflow(&mut harness, &provider).await;
    let chunks = compacted(&memory, 1).await;

    let folded = folded_ids(&chunks);
    assert!(
        folded.len() > 200,
        "the range past the first page arrived: {} messages",
        folded.len()
    );
    assert_eq!(
        folded,
        history[..folded.len()].to_vec(),
        "every message of the range arrived once, in order"
    );
}

#[tokio::test]
async fn a_plugin_that_has_not_finished_does_not_hold_the_summary_back() {
    let gates = Gates::new();
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    memory.hold_compacts(gates.clone());
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;
    grow(&harness.store, &mut history, 12, "続きの話").await;

    provider.push_script(vec![Step::FailWith(ProviderErrorKind::ContextOverflow)]);
    harness.exchange("やあ").await;
    // The fold is now held inside the hook, which has not answered yet.
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the plugin was handed its first chunk");

    tokio::time::timeout(Duration::from_secs(10), async {
        while harness
            .store
            .get_summary(&CompanionId::from(COMPANION))
            .await
            .expect("the summary is readable")
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the summary is saved while the plugin is still working through its range");

    // The chunk is still the plugin's to finish, and the cursor only moves once
    // it does.
    assert_eq!(
        memory.seen_compacts.lock().expect("compacts").len(),
        1,
        "one chunk was offered and is still in flight"
    );
    gates.proceed().await;
    memory.release_compacts();
    let folded = compacted(&memory, 1).await;
    assert_eq!(folded.len(), 1, "the chunk finished once it was let go");
}

/// The seq the test companion's summary covers up to.
async fn covered(store: &CoreStore) -> i64 {
    store
        .get_summary(&CompanionId::from(COMPANION))
        .await
        .expect("the summary is readable")
        .expect("a summary")
        .up_to_message_seq
}

#[tokio::test]
async fn an_overflow_during_a_slow_fold_still_compacts() {
    let gates = Gates::new();
    let memory =
        Arc::new(FakePlugin::hook("a.memory").registering_on(&[HookEvent::OnCompact], false, 100));
    memory.hold_compacts(gates.clone());
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone()]).await;
    let mut history = Vec::new();
    grow(&harness.store, &mut history, 30, "古い話").await;
    overflow(&mut harness, &provider).await;
    tokio::time::timeout(Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the plugin was handed its first chunk");
    // `overflow` left the first summary time to land.
    let first = covered(&harness.store).await;

    // The plugin still holds its chunk when the next prompt overflows.
    grow(&harness.store, &mut history, 30, "続きの話").await;
    provider.push_script(vec![Step::FailWith(ProviderErrorKind::ContextOverflow)]);
    harness.send("やあ").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while covered(&harness.store).await <= first {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the later overflow is compacted while the fold runs");
    assert_eq!(
        memory.seen_compacts.lock().expect("compacts").len(),
        1,
        "and the plugin is not folding twice at once"
    );

    // What the second range added is not lost to the plugin.
    memory.release_compacts();
    gates.proceed().await;
    harness.turn_events().await;
    overflow(&mut harness, &provider).await;
    grow(&harness.store, &mut history, 12, "最後の話").await;
    overflow(&mut harness, &provider).await;
    let folded = folded_ids(&compacted(&memory, 2).await);
    assert_eq!(folded[..], history[..folded.len()], "in order, once each");
    assert!(folded.len() > 60 - 8, "the second range was folded too");
}
