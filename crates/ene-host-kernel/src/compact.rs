//! Zero-wait background sliding compaction.
//!
//! Once a reply is done and the raw history has grown past a soft threshold,
//! the older half is folded into the summary behind the conversation. The core
//! summary and every plugin's `on_compact` hook run together, and the summary is
//! only committed while the conversation still belongs to the generation the
//! summary was computed from: an erase that lands in between bumps that
//! generation, so the computed summary is thrown away instead of describing a
//! history that no longer exists.

use crate::{
    KernelInner,
    clock::now_iso8601,
    error::KernelResult,
    models::{LanguageCall, SLOT_SUMMARY},
};
use ene_domain::{id::CompanionId, types::ModelPriority};
use ene_plugin_abi::{
    hooks::{CompactMessage, OnCompactInput},
    model::{Message, ToolChoice, UserContent},
};
use ene_store::{
    StoreError,
    timeline::{StoredMessage, SummaryUpdate},
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// How many messages stay raw after a compaction.
const KEEP_RAW: usize = 8;
/// How many messages one compaction reads.
const COMPACT_PAGE: u32 = 200;
/// Default model context window when an assignment specifies none.
const DEFAULT_CONTEXT_LENGTH: u64 = 32_768;
/// The output ceiling of one summary.
const SUMMARY_TOKENS: u32 = 600;

/// Starts a compaction behind the reply when the history has grown enough.
pub(crate) fn spawn_if_needed(inner: Arc<KernelInner>, companion_id: CompanionId) {
    spawn(inner, companion_id, false);
}

/// Starts a compaction of one companion whatever its history has grown to: a
/// context overflow says the next prompt does not fit the model.
pub(crate) fn spawn_forced(inner: Arc<KernelInner>, companion_id: CompanionId) {
    spawn(inner, companion_id, true);
}

/// Starts a compaction behind whatever asked for it, unless one is already
/// running for this companion.
fn spawn(inner: Arc<KernelInner>, companion_id: CompanionId, forced: bool) {
    tokio::spawn(async move {
        if !forced && !needs_compaction(&inner, &companion_id).await {
            return;
        }
        if !inner.claim_compaction(&companion_id) {
            return;
        }
        compact_now(&inner, &companion_id).await;
        inner.release_compaction(&companion_id);
    });
}

/// Soft compaction thresholds derived from the assigned model's `context_length`.
fn soft_thresholds(context_length: u64) -> (usize, usize) {
    let ctx = usize::try_from(context_length).unwrap_or(usize::MAX);
    let soft_chars = (ctx.saturating_mul(2).saturating_mul(65) / 100).max(2_000);
    let soft_messages = (ctx / 256).max(24);
    (soft_messages, soft_chars)
}

/// Whether the recent history passed either soft threshold for the active model.
///
/// Only what the summary does not already cover is counted: reading the whole
/// page would re-trigger a compaction on every turn once a companion has enough
/// messages, and fold the messages that are already summarised over and over.
async fn needs_compaction(inner: &Arc<KernelInner>, companion_id: &CompanionId) -> bool {
    let Some(messages) = unsummarised(inner, companion_id).await else {
        return false;
    };
    let context_length = inner
        .router
        .resolve_slot(
            crate::models::SLOT_LANGUAGE,
            Some(companion_id),
            ene_domain::types::Modality::Language,
            false,
        )
        .await
        .ok()
        .and_then(|resolved| {
            resolved
                .settings
                .get("context_length")
                .and_then(serde_json::Value::as_u64)
        })
        .filter(|&len| len >= 1_024)
        .unwrap_or(DEFAULT_CONTEXT_LENGTH);
    let (soft_messages, soft_chars) = soft_thresholds(context_length);
    let characters: usize = messages
        .iter()
        .map(|message| message.text.chars().count())
        .sum();
    messages.len() >= soft_messages || characters >= soft_chars
}

/// The messages the summary does not cover yet, oldest first.
async fn unsummarised(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
) -> Option<Vec<StoredMessage>> {
    let after = inner
        .store
        .get_summary(companion_id)
        .await
        .ok()
        .flatten()
        .map(|record| record.up_to_message_seq);
    let page = inner
        .store
        .list_history(Some(companion_id), None, after, COMPACT_PAGE)
        .await
        .ok()?;
    Some(page.messages)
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
    // An empty answer would replace a summary that still describes the history.
    let Some(summary) = summary.ok().filter(|summary| !summary.is_empty()) else {
        return;
    };
    commit(inner, companion_id, &range, &summary).await;
}

/// The range one compaction folds, with the generation it was read at.
struct FixedRange {
    /// The conversation generation this range belongs to.
    erase_generation: u64,
    input: OnCompactInput,
    up_to_message_seq: i64,
}

/// Fixes the older half of what the summary does not cover yet, or answers
/// nothing when that part is short.
async fn fixed_range(inner: &Arc<KernelInner>, companion_id: &CompanionId) -> Option<FixedRange> {
    let messages = unsummarised(inner, companion_id).await?;
    let keep = KEEP_RAW.min(messages.len());
    if messages.len() <= keep + 1 {
        return None;
    }
    let older = &messages[..messages.len() - keep];
    let last = older.last()?;
    Some(FixedRange {
        erase_generation: inner.erase_generation(),
        input: OnCompactInput {
            companion_id: companion_id.clone(),
            start_message_id: older[0].id.clone(),
            end_message_id: last.id.clone(),
            messages: older.iter().map(compact_message).collect(),
        },
        up_to_message_seq: last.seq,
    })
}

/// Commits the summary only while the conversation is still the one it
/// describes.
async fn commit(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
    range: &FixedRange,
    summary: &str,
) {
    if inner.erase_generation() != range.erase_generation {
        tracing::info!(
            companion = %companion_id,
            "the summary was discarded because the history was erased while it was written"
        );
        return;
    }
    let update = SummaryUpdate {
        companion_id: companion_id.clone(),
        up_to_message_id: range.input.end_message_id.clone(),
        up_to_message_seq: range.up_to_message_seq,
        summary_text: summary.to_owned(),
        updated_at: now_iso8601(),
    };
    report_commit(inner.store.save_summary(&update).await, companion_id);
    // What the summary now covers is never replayed, so the blobs only those
    // turns named are no longer kept.
    crate::refresh_blobs(inner, companion_id).await;
}

/// Records what became of one commit, without ever failing the job.
fn report_commit(saved: Result<(), StoreError>, companion_id: &CompanionId) {
    match saved {
        Ok(()) => {}
        Err(StoreError::NotFound(_)) => tracing::info!(
            companion = %companion_id,
            "the summary was discarded because the companion is gone"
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
    let mut messages = vec![Message::system(
        "これまでの会話の古い部分を、あとで読み返すための要約にしてください。\
         人物・約束・好み・決めたこと・未解決のことを残し、雑談の細部は落とします。\
         推測は書かず、要約本文だけを返します。",
    )];
    if let Some(previous) = previous.filter(|text| !text.trim().is_empty()) {
        messages.push(user_text(format!("これまでの要約:\n{previous}")));
    }
    messages.push(user_text(format!(
        "続きの会話:\n{}",
        transcript(&input.messages)
    )));
    let response = inner
        .router
        .language(
            LanguageCall {
                slot: SLOT_SUMMARY,
                companion_id: Some(&input.companion_id),
                messages,
                tools: Vec::new(),
                tool_choice: ToolChoice::None,
                reasoning: None,
                max_tokens: Some(SUMMARY_TOKENS),
                priority: ModelPriority::Background,
                local_only: false,
                cache_prefix_end: None,
                sink: None,
            },
            &CancellationToken::new(),
        )
        .await?;
    Ok(response.text().trim().to_owned())
}

/// One sentence the summary model reads as the person's side.
fn user_text(text: impl Into<String>) -> Message {
    Message::User {
        content: vec![UserContent::text(text)],
    }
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
    }
}
