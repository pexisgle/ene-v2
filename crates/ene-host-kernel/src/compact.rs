//! Zero-wait background sliding compaction.
//!
//! Once a reply is done and the raw history has grown past a soft threshold,
//! the older half is folded into the summary behind the conversation. The core
//! summary and every plugin's `on_compact` hook run together, and the summary is
//! only committed while the timeline generation it was computed from still
//! matches, so a `forget_messages` that lands in between discards it cleanly.

use crate::{
    KernelInner,
    clock::now_iso8601,
    error::KernelResult,
    models::{LanguageCall, SLOT_SUMMARY},
};
use ene_domain::{id::CompanionId, types::ModelPriority};
use ene_plugin_abi::{
    hooks::{CompactMessage, OnCompactInput},
    model::{ChatMessage, ChatRole},
};
use ene_store::timeline::{StoredMessage, SummaryUpdate};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// How many messages stay raw after a compaction.
const KEEP_RAW: usize = 8;
/// How many messages one compaction reads.
const COMPACT_PAGE: u32 = 60;
/// The soft threshold in messages.
const SOFT_MESSAGES: usize = 24;
/// The soft threshold in characters.
const SOFT_CHARS: usize = 6_000;
/// The output ceiling of one summary.
const SUMMARY_TOKENS: u32 = 600;

/// Starts a compaction behind the reply when the history has grown enough.
pub(crate) fn spawn_if_needed(inner: Arc<KernelInner>, companion_id: CompanionId) {
    tokio::spawn(async move {
        if !needs_compaction(&inner, &companion_id).await {
            return;
        }
        if !inner.claim_compaction(&companion_id) {
            return;
        }
        compact_now(&inner, &companion_id).await;
        inner.release_compaction(&companion_id);
    });
}

/// Whether the recent history passed either soft threshold.
async fn needs_compaction(inner: &Arc<KernelInner>, companion_id: &CompanionId) -> bool {
    let Ok(page) = inner
        .store
        .list_history(Some(companion_id), None, None, COMPACT_PAGE)
        .await
    else {
        return false;
    };
    let characters: usize = page
        .messages
        .iter()
        .map(|message| message.text.chars().count())
        .sum();
    page.messages.len() >= SOFT_MESSAGES || characters >= SOFT_CHARS
}

/// Folds the older part of one companion's timeline into its summary.
pub(crate) async fn compact_now(inner: &Arc<KernelInner>, companion_id: &CompanionId) {
    let Some(range) = fixed_range(inner, companion_id).await else {
        return;
    };
    let previous = inner
        .store
        .get_summary(companion_id)
        .await
        .ok()
        .flatten()
        .map(|record| record.summary_text);
    let cancel = CancellationToken::new();
    // The core summary and every plugin's `on_compact` hook see one range at once.
    let (summary, unfinished) = tokio::join!(
        summarise(inner, &range.input, previous.as_deref()),
        inner.plugins.run_on_compact(&range.input, &cancel),
    );
    if !unfinished.is_empty() {
        tracing::warn!(
            ?unfinished,
            "some plugins did not finish their compaction hooks"
        );
    }
    let Ok(summary) = summary else {
        return;
    };
    commit(inner, companion_id, &range, &summary).await;
}

/// The range one compaction folds, with the generation it was read at.
struct FixedRange {
    timeline_epoch: u64,
    input: OnCompactInput,
    up_to_message_seq: i64,
}

/// Fixes the older half of the timeline, or answers nothing when it is short.
async fn fixed_range(inner: &Arc<KernelInner>, companion_id: &CompanionId) -> Option<FixedRange> {
    let companion = inner.store.get_companion(companion_id).await.ok()??;
    let page = inner
        .store
        .list_history(Some(companion_id), None, None, COMPACT_PAGE)
        .await
        .ok()?;
    let keep = KEEP_RAW.min(page.messages.len());
    if page.messages.len() <= keep + 1 {
        return None;
    }
    let older = &page.messages[..page.messages.len() - keep];
    let last = older.last()?;
    Some(FixedRange {
        timeline_epoch: companion.timeline_epoch,
        input: OnCompactInput {
            companion_id: companion_id.clone(),
            timeline_epoch: companion.timeline_epoch,
            start_message_id: older[0].id.clone(),
            end_message_id: last.id.clone(),
            messages: older.iter().map(compact_message).collect(),
        },
        up_to_message_seq: last.seq,
    })
}

/// Commits the summary only while the generation still matches.
async fn commit(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
    range: &FixedRange,
    summary: &str,
) {
    let update = SummaryUpdate {
        up_to_message_id: range.input.end_message_id.clone(),
        up_to_message_seq: range.up_to_message_seq,
        summary_text: summary.to_owned(),
    };
    match inner
        .store
        .save_summary_if_epoch_matches(companion_id, range.timeline_epoch, &update, &now_iso8601())
        .await
    {
        Ok(true) => {}
        Ok(false) => tracing::info!(
            companion = %companion_id,
            "the summary was discarded because the timeline moved while it was written"
        ),
        Err(error) => tracing::warn!(%error, "the summary was not saved"),
    }
}

/// Asks the summary slot to fold the range into one paragraph.
async fn summarise(
    inner: &Arc<KernelInner>,
    input: &OnCompactInput,
    previous: Option<&str>,
) -> KernelResult<String> {
    let mut messages = vec![ChatMessage {
        role: ChatRole::System,
        text: "これまでの会話の古い部分を、あとで読み返すための要約にしてください。\
               人物・約束・好み・決めたこと・未解決のことを残し、雑談の細部は落とします。\
               推測は書かず、要約本文だけを返します。"
            .to_owned(),
        blob_ids: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }];
    if let Some(previous) = previous.filter(|text| !text.trim().is_empty()) {
        messages.push(ChatMessage {
            role: ChatRole::User,
            text: format!("これまでの要約:\n{previous}"),
            blob_ids: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    messages.push(ChatMessage {
        role: ChatRole::User,
        text: format!("続きの会話:\n{}", transcript(&input.messages)),
        blob_ids: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    });
    let response = inner
        .router
        .language(
            LanguageCall {
                slot: SLOT_SUMMARY,
                companion_id: Some(&input.companion_id),
                messages,
                tools: Vec::new(),
                max_tokens: Some(SUMMARY_TOKENS),
                priority: ModelPriority::Background,
                local_only: false,
                sink: None,
            },
            &CancellationToken::new(),
        )
        .await?;
    Ok(response.text.trim().to_owned())
}

/// The raw range as the summary model reads it.
fn transcript(messages: &[CompactMessage]) -> String {
    messages
        .iter()
        .map(|message| {
            format!(
                "{} {}: {}",
                message.created_at, message.speaker_name, message.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One stored message as an `on_compact` hook reads it.
fn compact_message(message: &StoredMessage) -> CompactMessage {
    CompactMessage {
        id: message.id.clone(),
        speaker_kind: message.speaker_kind,
        speaker_name: message.speaker_name.clone(),
        text: message.text.clone(),
        created_at: message.created_at.clone(),
        // A message still on this timeline was not forgotten here; whether
        // another companion forgot it lives in the memory plugin's records,
        // which the kernel does not keep.
        forgotten_by_other: false,
    }
}
