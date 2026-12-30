//! Zero-wait background sliding compaction.
//!
//! Once a reply is done and the raw history has grown past a soft threshold,
//! the older half is folded into the summary behind the conversation. The core
//! summary and every plugin's `on_compact` hook start together, and each goes at
//! its own speed: the summary is committed as soon as it is ready, while the
//! plugins may still be working through their chunks. It is only committed while
//! the conversation still belongs to the generation the summary was computed
//! from: an erase that lands in between bumps that generation, so the computed
//! summary is thrown away instead of describing a history that no longer
//! exists.
//!
//! The plugins do not share the summary's luck. Each one keeps its own durable
//! cursor — the seq of the last message it finished — so a hook that failed or
//! timed out is handed the same chunk at the next compaction instead of losing
//! its range, and a summary that failed never re-offers a range a plugin has
//! already folded.

use crate::{
    KernelInner,
    clock::now_iso8601,
    error::KernelResult,
    models::{LanguageCall, SLOT_SUMMARY},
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
    timeline::{StoredMessage, SummaryUpdate},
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
        let range = fixed_range(&inner, &companion_id).await;
        // The plugins fold beside the summary and past its end: one that takes
        // minutes must not refuse the compaction a later overflow asks for.
        // While they are at it a new range starts no second fold, because each
        // plugin's cursor offers it the rest at the next compaction.
        if let Some(range) = &range
            && inner.claim_folding(&companion_id)
        {
            let (inner, fold) = (Arc::clone(&inner), range.fold());
            tokio::spawn(async move {
                fold_for_plugins(&inner, &fold).await;
                inner.release_folding(&fold.companion_id);
            });
        }
        if let Some(range) = &range {
            summarise_range(&inner, &companion_id, range).await;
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
///
/// Only what the summary does not already cover is counted: reading the whole
/// page would re-trigger a compaction on every turn once a companion has enough
/// messages, and fold the messages that are already summarised over and over.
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

/// The messages the summary does not cover yet, oldest first, with the seq it
/// covers up to.
async fn unsummarised(
    inner: &Arc<KernelInner>,
    companion_id: &CompanionId,
) -> Option<(Option<i64>, Vec<StoredMessage>)> {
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
    Some((after, page.messages))
}

/// Folds one range of a companion's timeline into its summary. An empty answer
/// would replace a summary that still describes the history, so it is no answer
/// at all.
async fn summarise_range(inner: &Arc<KernelInner>, companion_id: &CompanionId, range: &FixedRange) {
    let previous = inner
        .store
        .get_summary(companion_id)
        .await
        .ok()
        .flatten()
        .map(|record| record.summary_text);
    let summary = summarise(inner, &range.input, previous.as_deref()).await;
    if let Some(summary) = summary.ok().filter(|summary| !summary.is_empty()) {
        commit(inner, companion_id, range, &summary).await;
    }
}

/// Hands every plugin what it has not folded yet. Each one folds behind its own
/// cursor in its own job, so a hook that is slow, failing or missing holds up
/// neither the summary nor the plugin next to it.
async fn fold_for_plugins(inner: &Arc<KernelInner>, fold: &Fold) {
    let mut jobs = Vec::new();
    for plugin_id in inner.plugins.on_compact_plugins() {
        let inner = Arc::clone(inner);
        let fold = fold.clone();
        jobs.push(tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let finished = fold_for_plugin(&inner, &plugin_id, &fold, &cancel).await;
            (!finished).then_some(plugin_id)
        }));
    }
    for job in jobs {
        match job.await {
            Ok(Some(plugin_id)) => tracing::warn!(
                plugin = %plugin_id,
                companion = %fold.companion_id,
                "a plugin stopped before its range was folded, so it is offered again"
            ),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    companion = %fold.companion_id,
                    "a plugin's fold broke off"
                );
            }
        }
    }
}

/// The range one compaction folds, with the generation it was read at.
struct FixedRange {
    /// The conversation generation this range belongs to.
    erase_generation: u64,
    input: OnCompactInput,
    /// The seq the summary covered before this compaction, where a plugin
    /// without a cursor starts.
    covered_before: Option<i64>,
    up_to_message_seq: i64,
}

impl FixedRange {
    /// The same range as every plugin's cursor reads it.
    fn fold(&self) -> Fold {
        Fold {
            companion_id: self.input.companion_id.clone(),
            covered_before: self.covered_before,
            up_to_seq: self.up_to_message_seq,
            erase_generation: self.erase_generation,
        }
    }
}

/// The place one compaction folds, as one plugin's cursor reads it.
#[derive(Clone, Debug)]
struct Fold {
    companion_id: CompanionId,
    /// The seq the summary covered before this compaction.
    covered_before: Option<i64>,
    /// The seq of the last message the range folds.
    up_to_seq: i64,
    /// The conversation generation the range was read at.
    erase_generation: u64,
}

/// Fixes the older half of what the summary does not cover yet, or answers
/// nothing when that part is short.
async fn fixed_range(inner: &Arc<KernelInner>, companion_id: &CompanionId) -> Option<FixedRange> {
    let (covered_before, messages) = unsummarised(inner, companion_id).await?;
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
        covered_before,
        up_to_message_seq: last.seq,
    })
}

/// Hands one plugin every message after its own cursor, in chunks, and answers
/// whether it finished them all.
///
/// A chunk the plugin answered `Ok` for is never offered again, and one it
/// failed or timed out on is: the cursor only moves over what it has done.
async fn fold_for_plugin(
    inner: &Arc<KernelInner>,
    plugin_id: &PluginId,
    fold: &Fold,
    cancel: &CancellationToken,
) -> bool {
    let after = match cursor_of(inner, plugin_id, &fold.companion_id).await {
        Some(cursor) => cursor.up_to_seq,
        // A plugin that has no cursor yet starts where the summary stood before
        // this compaction, so nothing it was never handed is skipped. Where that
        // is becomes its cursor at once: a chunk it fails on is offered again,
        // rather than being replaced by a later range next time.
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
        // The history may have been erased while the hook ran: a cursor left
        // behind would point into a timeline that is gone, exactly as a
        // committed summary would ([`commit`]).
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
                output_schema: None,
                reasoning: None,
                max_tokens: Some(SUMMARY_TOKENS),
                temperature: None,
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
