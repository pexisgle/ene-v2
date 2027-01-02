//! Zero-wait background sliding compaction: the older half of the history is
//! folded into the summary behind the conversation.
//!
//! The summary is only committed while the conversation still belongs to the
//! generation it was computed from, so an erase in between throws it away.
//! Every plugin keeps its own durable cursor, so a hook that failed or timed out
//! is handed the same chunk at the next compaction instead of losing its range.

use crate::{
    KernelInner,
    error::KernelResult,
    models::{LanguageCall, SLOT_SUMMARY},
    resident::clock::now_iso8601,
};
use ene_domain::{
    id::{CompanionId, PluginId},
    types::ModelPriority,
};
use ene_plugin_abi::{
    hooks::{CompactMessage, OnCompactInput},
    model::{Message, ToolChoice, UserContent},
};
use ene_store::{
    CoreStore, StoreError,
    timeline::{StoredMessage, SummaryRecord},
};
use serde::{Deserialize, Serialize};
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
/// How much text one plugin is handed at once. A single longer message is a
/// chunk of its own, because a message is never split.
const CHUNK_CHARS: usize = 6_000;
/// The `records` kind of one plugin's place in one companion's timeline.
const KIND_COMPACT_CURSOR: &str = "compact_cursor";

/// Where one plugin stopped in one companion's timeline, kept across restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CompactCursor {
    plugin_id: PluginId,
    companion_id: CompanionId,
    /// The seq of the last message that plugin finished.
    up_to_seq: i64,
}

/// Starts a compaction behind whatever asked for it, unless one is already
/// running for this companion. `forced` folds whatever the history has grown
/// to, which a context overflow asks for.
pub(crate) fn spawn(inner: Arc<KernelInner>, companion_id: CompanionId, forced: bool) {
    tokio::spawn(async move {
        if !forced && !needs_compaction(&inner, &companion_id).await {
            return;
        }
        if !inner.claim_compaction(&companion_id) {
            return;
        }
        let range = fixed_range(&inner, &companion_id).await;
        // The plugins fold beside the summary and past its end: one that takes
        // minutes must not refuse the compaction a later overflow asks for.
        // While they are at it a new range starts no second fold, because each
        // plugin's cursor offers it the rest at the next compaction.
        if let Some(range) = &range
            && inner.claim_folding(&companion_id)
        {
            let (inner, range) = (Arc::clone(&inner), Arc::clone(range));
            tokio::spawn(async move {
                fold_for_plugins(&inner, &range).await;
                inner.release_folding(&range.companion_id);
            });
        }
        if let Some(range) = &range {
            summarise_range(&inner, range).await;
        }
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
/// Only what the summary does not already cover is counted, or a companion with
/// enough messages would fold its summarised history again on every turn.
async fn needs_compaction(inner: &Arc<KernelInner>, companion_id: &CompanionId) -> bool {
    let Some((_, messages)) = unsummarised(inner, companion_id).await else {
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

/// The messages the summary does not cover yet, oldest first, with the summary
/// that covers them.
async fn unsummarised(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
) -> Option<(Option<SummaryRecord>, Vec<StoredMessage>)> {
    // A summary that cannot be read is not a missing one: folding without it
    // would replace it and lose what it says.
    let summary = inner.store.get_summary(companion_id).await.ok()?;
    let after = summary.as_ref().map(|record| record.up_to_message_seq);
    let page = inner
        .store
        .list_history(Some(companion_id), None, after, COMPACT_PAGE)
        .await
        .ok()?;
    Some((summary, page.messages))
}

/// Folds one range of a companion's timeline into its summary. An empty answer
/// would replace a summary that still describes the history, so it commits
/// nothing.
async fn summarise_range(inner: &Arc<KernelInner>, range: &Compaction) {
    let summary = summarise(inner, range).await;
    if let Some(summary) = summary.ok().filter(|summary| !summary.is_empty()) {
        commit(inner, range, &summary).await;
    }
}

/// Hands every plugin what it has not folded yet, each behind its own cursor in
/// its own job, so a slow or failing hook holds up neither the summary nor the
/// plugin beside it.
async fn fold_for_plugins(inner: &Arc<KernelInner>, range: &Arc<Compaction>) {
    let mut jobs = Vec::new();
    for plugin_id in inner.plugins.on_compact_plugins() {
        let (inner, range) = (Arc::clone(inner), Arc::clone(range));
        jobs.push(tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let finished = fold_for_plugin(&inner, &plugin_id, &range, &cancel).await;
            (!finished).then_some(plugin_id)
        }));
    }
    for job in jobs {
        match job.await {
            Ok(Some(plugin_id)) => tracing::warn!(
                plugin = %plugin_id,
                companion = %range.companion_id,
                "a plugin stopped before its range was folded, so it is offered again"
            ),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    companion = %range.companion_id,
                    "a plugin's fold broke off"
                );
            }
        }
    }
}

/// One compaction: the range it folds, and what it needs to describe the
/// conversation it was read from.
#[derive(Clone, Debug)]
struct Compaction {
    companion_id: CompanionId,
    /// The conversation generation the range belongs to.
    erase_generation: u64,
    /// The seq the summary covered before this compaction, where a plugin
    /// without a cursor starts.
    covered_before: Option<i64>,
    /// The seq of the last message the range folds.
    up_to_seq: i64,
    /// The summary text before this compaction.
    previous: Option<String>,
    /// The older half of what the summary does not cover, as the summary and
    /// every plugin read it.
    messages: Vec<CompactMessage>,
}

/// Fixes the older half of what the summary does not cover yet, or answers
/// nothing when that part is short.
async fn fixed_range(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
) -> Option<Arc<Compaction>> {
    // Read before the messages, so an erase that starts after this is noticed.
    let erase_generation = inner.erase_generation();
    let (summary, messages) = unsummarised(inner, companion_id).await?;
    let covered_before = summary.as_ref().map(|record| record.up_to_message_seq);
    let previous = summary.map(|record| record.summary_text);
    let keep = KEEP_RAW.min(messages.len());
    if messages.len() <= keep + 1 {
        return None;
    }
    let older = &messages[..messages.len() - keep];
    let last = older.last()?;
    Some(Arc::new(Compaction {
        companion_id: companion_id.clone(),
        erase_generation,
        covered_before,
        up_to_seq: last.seq,
        previous,
        messages: older.iter().map(compact_message).collect(),
    }))
}

/// Hands one plugin every message after its own cursor, in chunks, and answers
/// whether it finished them all. The cursor only moves over what it has done, so
/// a chunk it failed or timed out on is offered again.
async fn fold_for_plugin(
    inner: &Arc<KernelInner>,
    plugin_id: &PluginId,
    fold: &Compaction,
    cancel: &CancellationToken,
) -> bool {
    let after = match cursor_of(inner, plugin_id, &fold.companion_id).await {
        Some(cursor) => cursor.up_to_seq,
        // A plugin with no cursor starts where the summary stood before this
        // compaction, so nothing it was never handed is skipped, and a chunk it
        // fails on is offered again rather than skipped by a later range.
        None => {
            let start = fold.covered_before.unwrap_or(0);
            set_cursor(inner, plugin_id, &fold.companion_id, start).await;
            start
        }
    };
    let pending = pending_messages(inner, &fold.companion_id, after, fold.up_to_seq).await;
    for chunk in chunks(pending) {
        let Some((first, last)) = chunk.first().zip(chunk.last()) else {
            return true;
        };
        let input = OnCompactInput {
            companion_id: fold.companion_id.clone(),
            start_message_id: first.id.clone(),
            end_message_id: last.id.clone(),
            messages: chunk.iter().map(compact_message).collect(),
        };
        if !inner
            .plugins
            .run_on_compact_for(plugin_id, &input, cancel)
            .await
        {
            return false;
        }
        // An erase while the hook ran leaves a cursor pointing into a timeline
        // that is gone, exactly as a committed summary would ([`commit`]).
        if inner.erase_generation() != fold.erase_generation {
            tracing::info!(
                plugin = %plugin_id,
                companion = %fold.companion_id,
                "a plugin's compaction cursor was dropped because the history was erased"
            );
            return false;
        }
        set_cursor(inner, plugin_id, &fold.companion_id, last.seq).await;
    }
    true
}

/// Every message of one companion after `after` and up to `up_to`, following as
/// many pages as it takes: a range longer than one page is still folded whole.
async fn pending_messages(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
    after: i64,
    up_to: i64,
) -> Vec<StoredMessage> {
    let mut messages = Vec::new();
    let mut cursor = after;
    loop {
        let page = match inner
            .store
            .list_history(Some(companion_id), None, Some(cursor), COMPACT_PAGE)
            .await
        {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(%error, companion = %companion_id, "a compaction range was not read");
                return messages;
            }
        };
        let mut reached_end = !page.has_more;
        for message in page.messages {
            if message.seq > up_to {
                reached_end = true;
                break;
            }
            cursor = message.seq;
            messages.push(message);
        }
        if reached_end {
            return messages;
        }
    }
}

/// One range split at message boundaries, about [`CHUNK_CHARS`] of text each.
fn chunks(messages: Vec<StoredMessage>) -> Vec<Vec<StoredMessage>> {
    let mut chunks: Vec<Vec<StoredMessage>> = Vec::new();
    let mut current: Vec<StoredMessage> = Vec::new();
    let mut characters = 0;
    for message in messages {
        let length = message.text.chars().count();
        if !current.is_empty() && characters + length > CHUNK_CHARS {
            chunks.push(std::mem::take(&mut current));
            characters = 0;
        }
        characters += length;
        current.push(message);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// The cursor one plugin has in one companion's timeline.
async fn cursor_of(
    inner: &Arc<KernelInner>,
    plugin_id: &PluginId,
    companion_id: &CompanionId,
) -> Option<CompactCursor> {
    let record = inner
        .store
        .get_record::<CompactCursor>(KIND_COMPACT_CURSOR, &cursor_id(plugin_id, companion_id))
        .await;
    match record {
        Ok(record) => record.map(|record| record.value),
        Err(error) => {
            tracing::warn!(%error, plugin = %plugin_id, "a compaction cursor was not read");
            None
        }
    }
}

/// Records how far one plugin got in one companion's timeline.
async fn set_cursor(
    inner: &Arc<KernelInner>,
    plugin_id: &PluginId,
    companion_id: &CompanionId,
    up_to_seq: i64,
) {
    let id = cursor_id(plugin_id, companion_id);
    let revision = inner
        .store
        .get_record::<CompactCursor>(KIND_COMPACT_CURSOR, &id)
        .await
        .ok()
        .flatten()
        .map_or(0, |record| record.revision);
    let cursor = CompactCursor {
        plugin_id: plugin_id.clone(),
        companion_id: companion_id.clone(),
        up_to_seq,
    };
    if let Err(error) = inner
        .store
        .put_record(KIND_COMPACT_CURSOR, &id, revision, &cursor, &now_iso8601())
        .await
    {
        tracing::warn!(%error, plugin = %plugin_id, "a compaction cursor was not saved");
    }
}

/// The record id one cursor is kept under.
fn cursor_id(plugin_id: &PluginId, companion_id: &CompanionId) -> String {
    format!("{plugin_id}:{companion_id}")
}

/// Removes the cursors that point into data which is gone: one companion's, one
/// plugin's, or every one when neither is named.
pub(crate) async fn forget_cursors(
    store: &CoreStore,
    companion_id: Option<&CompanionId>,
    plugin_id: Option<&PluginId>,
) {
    let records = match store
        .list_records::<CompactCursor>(KIND_COMPACT_CURSOR)
        .await
    {
        Ok(records) => records,
        Err(error) => {
            tracing::warn!(%error, "the compaction cursors were not read");
            return;
        }
    };
    for record in records {
        let cursor = record.value;
        if companion_id.is_some_and(|companion| &cursor.companion_id != companion)
            || plugin_id.is_some_and(|plugin| &cursor.plugin_id != plugin)
        {
            continue;
        }
        if let Err(error) = store
            .delete_record(KIND_COMPACT_CURSOR, record.id.as_str())
            .await
        {
            tracing::warn!(%error, "a compaction cursor was not removed");
        }
    }
}

/// Commits the summary only while the conversation is still the one it
/// describes.
async fn commit(inner: &Arc<KernelInner>, range: &Compaction, summary: &str) {
    let Some(last) = range.messages.last() else {
        return;
    };
    if inner.erase_generation() != range.erase_generation {
        tracing::info!(
            companion = %range.companion_id,
            "the summary was discarded because the history was erased while it was written"
        );
        return;
    }
    let update = SummaryRecord {
        companion_id: range.companion_id.clone(),
        up_to_message_id: last.id.clone(),
        up_to_message_seq: range.up_to_seq,
        summary_text: summary.to_owned(),
        updated_at: now_iso8601(),
    };
    report_commit(inner.store.save_summary(&update).await, &range.companion_id);
    // What the summary now covers is never replayed, so the blobs only those
    // turns named are no longer kept.
    crate::refresh_blobs(inner, &range.companion_id).await;
}

/// Records what became of one commit, without ever failing the job.
fn report_commit(saved: Result<(), StoreError>, companion_id: &CompanionId) {
    match saved {
        Ok(()) => {}
        Err(StoreError::NotFound(_)) => tracing::info!(
            companion = %companion_id,
            "the summary was discarded because the history it covers is gone"
        ),
        Err(error) => tracing::warn!(%error, "the summary was not saved"),
    }
}

/// Asks the summary slot to fold the range into one paragraph.
async fn summarise(inner: &Arc<KernelInner>, range: &Compaction) -> KernelResult<String> {
    let mut messages = vec![Message::system(
        "これまでの会話の古い部分を、あとで読み返すための要約にしてください。\
         人物・約束・好み・決めたこと・未解決のことを残し、雑談の細部は落とします。\
         推測は書かず、要約本文だけを返します。",
    )];
    if let Some(previous) = range
        .previous
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        messages.push(user_text(format!("これまでの要約:\n{previous}")));
    }
    messages.push(user_text(format!(
        "続きの会話:\n{}",
        transcript(&range.messages)
    )));
    let response = inner
        .router
        .language(
            LanguageCall {
                slot: SLOT_SUMMARY,
                companion_id: Some(&range.companion_id),
                messages,
                tools: Vec::new(),
                tool_choice: ToolChoice::None,
                output_schema: None,
                reasoning: None,
                max_tokens: Some(SUMMARY_TOKENS),
                temperature: None,
                priority: ModelPriority::Background,
                local_only: false,
                cache_prefix_end: None,
                delta_tx: None,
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
