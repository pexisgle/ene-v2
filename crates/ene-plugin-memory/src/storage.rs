//! The single source of the plugin's storage layout, and the erase it owes the
//! host.
//!
//! Episodic memories live only in the host's namespaced hybrid index
//! (`HostContext::index_*`), one document per fact, with the bookkeeping the
//! recall weights need in its metadata. Everything else — the two premise
//! memos, `Growth`, `Mind`, the work-session memos and the compaction
//! watermark — lives in the host's namespaced KV (`HostContext::storage_*`).
//! Nothing is kept twice, so one erase takes a fact out of the prompt, the
//! index and the settings screen at once.
//!
//! Every record here is conversation-derived, so it is written with
//! [`DataClass::Conversation`] and a history erase removes it.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Result;
use ene_domain::id::{CompanionId, MessageId};
use ene_plugin_abi::actions::MindState;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{EraseScope, OnCompanionDeletedInput, OnHistoryErasedInput};
use ene_plugin_abi::host::{HostContext, IndexDocument, IndexHit, IndexQuery};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::MemoryPlugin;

/// The key of the shared objective-facts premise memo.
pub(crate) const PREMISE_SHARED_KEY: &str = "premise/shared";
/// The key prefix of the per-companion relationship premise memo.
pub(crate) const PREMISE_COMPANION_PREFIX: &str = "premise/companion/";
/// The key prefix of a companion's `Growth`.
pub(crate) const GROWTH_PREFIX: &str = "growth/";
/// The key prefix of a companion's `Mind`.
pub(crate) const MIND_PREFIX: &str = "mind/";
/// The key prefix of a work context's environment memo.
pub(crate) const CONTEXT_PREFIX: &str = "context/";
/// The key prefix of a companion's compaction watermark.
pub(crate) const COMPACT_PREFIX: &str = "compact/";

/// The scope a work-session environment memo takes when the call names none.
pub(crate) const DEFAULT_CONTEXT_SCOPE: &str = "default";

/// How many characters a premise memo may hold before it is trimmed.
pub(crate) const PREMISE_BUDGET: usize = 1_500;
/// How many characters a work context memo may hold before it is trimmed.
pub(crate) const CONTEXT_BUDGET: usize = 2_000;
/// How many characters one episodic memory's text may hold.
pub(crate) const MEMORY_TEXT_BUDGET: usize = 600;
/// How many tendencies `Growth` holds at most.
pub(crate) const MAX_GROWTH_ITEMS: usize = 20;

/// The importance a memory keeps at least while it is normally recalled.
pub(crate) const MIN_RECALL_IMPORTANCE: f64 = 2.0;
/// The highest importance a memory can carry.
pub(crate) const MAX_IMPORTANCE: f64 = 9.0;
/// The importance a memory takes when the reflection names none.
pub(crate) const DEFAULT_IMPORTANCE: f64 = 4.0;
/// The importance a superseded memory is lowered to: kept as history, but out
/// of the way of the memory that replaced it.
pub(crate) const SUPERSEDED_IMPORTANCE: f64 = 2.0;

/// The most documents one listing pass reads.
const MAX_LISTED: usize = 500;

/// The key of a companion's relationship premise memo.
pub(crate) fn premise_companion_key(companion: &CompanionId) -> String {
    format!("{PREMISE_COMPANION_PREFIX}{companion}")
}

/// The key of a companion's `Growth`.
pub(crate) fn growth_key(companion: &CompanionId) -> String {
    format!("{GROWTH_PREFIX}{companion}")
}

/// The key of a companion's `Mind`.
pub(crate) fn mind_key(companion: &CompanionId) -> String {
    format!("{MIND_PREFIX}{companion}")
}

/// The key of one work context's environment memo.
pub(crate) fn context_key(scope: &str) -> String {
    format!("{CONTEXT_PREFIX}{scope}")
}

/// The key of a companion's compaction watermark.
pub(crate) fn compact_key(companion: &CompanionId) -> String {
    format!("{COMPACT_PREFIX}{companion}")
}

/// A user premise memo: one bounded block of always-relevant context.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PremiseRecord {
    #[serde(default)]
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) updated_at: String,
    #[serde(default)]
    pub(crate) revision: u64,
}

/// One tendency `Growth` recorded, with the id the settings screen edits by.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GrowthItem {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) updated_at: String,
}

/// A companion's `Growth`: how it has come to speak and hold itself, written
/// down by Slow Reflection only. This is a record of change, never a rule.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GrowthRecord {
    #[serde(default)]
    pub(crate) items: Vec<GrowthItem>,
    #[serde(default)]
    pub(crate) updated_at: String,
    #[serde(default)]
    pub(crate) revision: u64,
}

/// One work context's environment memo, kept to the hands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContextMemoryRecord {
    #[serde(default)]
    pub(crate) text: String,
    #[serde(default)]
    pub(crate) updated_at: String,
}

/// Where the last compaction stopped, so a repeated `on_compact` is a no-op.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompactState {
    #[serde(default)]
    pub(crate) last_end_message_id: Option<String>,
    #[serde(default)]
    pub(crate) compaction_count: u64,
    #[serde(default)]
    pub(crate) last_reflection_at: Option<String>,
}

/// The bookkeeping one episodic memory's index document carries.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct MemoryMetadata {
    /// How much the memory matters, `0` (forgotten) to `9`.
    #[serde(default)]
    pub(crate) importance: f64,
    /// The messages this memory was built from.
    #[serde(default)]
    pub(crate) source_message_ids: Vec<MessageId>,
    #[serde(default)]
    pub(crate) created_at: String,
    #[serde(default)]
    pub(crate) updated_at: String,
    /// When the memory was last confirmed *used*, not merely injected.
    #[serde(default)]
    pub(crate) last_accessed_at: String,
    #[serde(default)]
    pub(crate) revision: u64,
    /// The id of the memory this one replaced, when it replaced one.
    #[serde(default)]
    pub(crate) supersedes: Option<String>,
}

impl MemoryMetadata {
    /// The bookkeeping of a memory stored now.
    pub(crate) fn fresh(importance: f64, source_message_ids: Vec<MessageId>, now: &str) -> Self {
        Self {
            importance,
            source_message_ids,
            created_at: now.to_owned(),
            updated_at: now.to_owned(),
            last_accessed_at: now.to_owned(),
            revision: 0,
            supersedes: None,
        }
    }
}

/// Now, as the host's ISO 8601 timestamps read.
pub(crate) fn now_iso8601() -> String {
    jiff::Timestamp::now().to_string()
}

/// How many hours ago `then` was, or [`f64::INFINITY`] when it does not parse.
pub(crate) fn age_hours(then: &str) -> f64 {
    let Ok(then) = then.parse::<jiff::Timestamp>() else {
        return f64::INFINITY;
    };
    let since = jiff::Timestamp::now().duration_since(then);
    (since.as_secs_f64() / 3_600.0).max(0.0)
}

/// `text`, trimmed to at most `budget` characters and marked when it was cut.
pub(crate) fn clamp_chars(text: &str, budget: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= budget {
        return trimmed.to_owned();
    }
    let kept: String = trimmed.chars().take(budget.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// One KV record, or the default one when it was never written.
async fn load<T: DeserializeOwned + Default>(
    context: &Arc<dyn HostContext>,
    key: &str,
) -> Result<T> {
    let Some(value) = context.storage_get(key).await? else {
        return Ok(T::default());
    };
    Ok(serde_json::from_value(value).unwrap_or_else(|error| {
        tracing::warn!(%error, key, "ene.memory reads a record it cannot parse");
        T::default()
    }))
}

/// Writes one KV record as conversation-derived data.
async fn save<T: Serialize>(context: &Arc<dyn HostContext>, key: &str, record: &T) -> Result<()> {
    let value = serde_json::to_value(record)?;
    context
        .storage_set(key, value, DataClass::Conversation)
        .await
}

/// The shared objective-facts premise memo.
pub(crate) async fn load_shared_premise(context: &Arc<dyn HostContext>) -> Result<PremiseRecord> {
    load(context, PREMISE_SHARED_KEY).await
}

/// The per-companion relationship premise memo.
pub(crate) async fn load_companion_premise(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<PremiseRecord> {
    load(context, &premise_companion_key(companion)).await
}

/// Reads one premise memo by its KV key, shared or companion.
pub(crate) async fn load_premise(
    context: &Arc<dyn HostContext>,
    key: &str,
) -> Result<PremiseRecord> {
    load(context, key).await
}

/// Writes one premise memo by its KV key, shared or companion.
pub(crate) async fn save_premise(
    context: &Arc<dyn HostContext>,
    key: &str,
    record: &PremiseRecord,
) -> Result<()> {
    save(context, key, record).await
}

/// A companion's `Growth`.
pub(crate) async fn load_growth(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<GrowthRecord> {
    load(context, &growth_key(companion)).await
}

/// Writes a companion's `Growth`.
pub(crate) async fn save_growth(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    record: &GrowthRecord,
) -> Result<()> {
    save(context, &growth_key(companion), record).await
}

/// A companion's `Mind`, when it has one.
pub(crate) async fn load_mind(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<Option<MindState>> {
    let Some(value) = context.storage_get(&mind_key(companion)).await? else {
        return Ok(None);
    };
    match serde_json::from_value(value) {
        Ok(state) => Ok(Some(state)),
        Err(error) => {
            tracing::warn!(%error, "ene.memory reads a mind it cannot parse");
            Ok(None)
        }
    }
}

/// Writes a companion's `Mind`.
pub(crate) async fn save_mind(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    state: &MindState,
) -> Result<()> {
    save(context, &mind_key(companion), state).await
}

/// The empty `Mind` a companion has before anything was written down.
pub(crate) fn empty_mind(companion: &CompanionId) -> MindState {
    MindState {
        companion_id: companion.clone(),
        emotion: String::new(),
        relationship: String::new(),
        tendency: String::new(),
        interest: String::new(),
        revision: 0,
        updated_at: String::new(),
    }
}

/// One work context's environment memo, when it has one.
pub(crate) async fn load_context_memory(
    context: &Arc<dyn HostContext>,
    scope: &str,
) -> Result<ContextMemoryRecord> {
    load(context, &context_key(scope)).await
}

/// Writes one work context's environment memo.
pub(crate) async fn save_context_memory(
    context: &Arc<dyn HostContext>,
    scope: &str,
    record: &ContextMemoryRecord,
) -> Result<()> {
    save(context, &context_key(scope), record).await
}

/// The first non-empty environment memo of `scopes`, in order.
pub(crate) async fn first_context_memory(
    context: &Arc<dyn HostContext>,
    scopes: &[String],
) -> Result<Option<String>> {
    for scope in scopes {
        let record = load_context_memory(context, scope).await?;
        if !record.text.trim().is_empty() {
            return Ok(Some(record.text));
        }
    }
    Ok(None)
}

/// A companion's compaction watermark.
pub(crate) async fn load_compact(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<CompactState> {
    load(context, &compact_key(companion)).await
}

/// Writes a companion's compaction watermark.
pub(crate) async fn save_compact(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    state: &CompactState,
) -> Result<()> {
    save(context, &compact_key(companion), state).await
}

/// The bookkeeping an index document carries, tolerantly read.
pub(crate) fn metadata_of(value: &Value) -> MemoryMetadata {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

/// One episodic memory's index document.
pub(crate) fn memory_document(
    id: &str,
    companion_id: Option<CompanionId>,
    text: &str,
    metadata: &MemoryMetadata,
    embedding: Option<(Vec<f32>, String)>,
) -> Result<IndexDocument> {
    let (vector, space) = match embedding {
        Some((vector, space)) => (Some(vector), Some(space)),
        None => (None, None),
    };
    Ok(IndexDocument {
        id: id.to_owned(),
        companion_id,
        data_class: DataClass::Conversation,
        text: text.to_owned(),
        metadata: serde_json::to_value(metadata)?,
        embedding: vector,
        embedding_space_id: space,
    })
}

/// The metadata of one index hit.
pub(crate) fn hit_metadata(hit: &IndexHit) -> MemoryMetadata {
    metadata_of(&hit.metadata)
}

/// Reads one episodic memory by id.
pub(crate) async fn get_memory(
    context: &Arc<dyn HostContext>,
    id: &str,
) -> Result<Option<IndexDocument>> {
    context.index_get(id).await
}

/// Writes one episodic memory.
pub(crate) async fn put_memory(
    context: &Arc<dyn HostContext>,
    document: IndexDocument,
) -> Result<()> {
    context.index_put(document).await
}

/// Deletes one episodic memory, whether or not it was there.
pub(crate) async fn delete_memory(context: &Arc<dyn HostContext>, id: &str) -> Result<()> {
    context.index_delete(id).await
}

/// Searches the episodic memories one companion may recall.
pub(crate) async fn search_memories(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    text: Option<String>,
    embedding: Option<(Vec<f32>, String)>,
    limit: usize,
) -> Result<Vec<IndexHit>> {
    let (vector, space) = match embedding {
        Some((vector, space)) => (Some(vector), Some(space)),
        None => (None, None),
    };
    let query = IndexQuery {
        offset: 0,
        companion_id: Some(companion.clone()),
        include_shared: true,
        text,
        embedding: vector,
        embedding_space_id: space,
        limit,
    };
    context.index_search(query).await
}

/// Lists one companion's episodic memories, shared ones included.
pub(crate) async fn list_memories(
    context: &Arc<dyn HostContext>,
    companion: Option<&CompanionId>,
    text: Option<String>,
    limit: usize,
) -> Result<Vec<IndexHit>> {
    let query = IndexQuery {
        companion_id: companion.cloned(),
        include_shared: true,
        text,
        limit,
        ..IndexQuery::default()
    };
    context.index_search(query).await
}

/// The ids of every episodic memory `companion` owns, shared ones excluded.
async fn companion_memory_ids(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<Vec<String>> {
    let query = IndexQuery {
        companion_id: Some(companion.clone()),
        include_shared: false,
        limit: MAX_LISTED,
        ..IndexQuery::default()
    };
    let hits = context.index_search(query).await?;
    Ok(hits.into_iter().map(|hit| hit.id).collect())
}

/// Removes one companion's own claims on the premise, `Growth`, `Mind` and
/// compaction keys.
async fn erase_companion_records(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<()> {
    for key in [
        mind_key(companion),
        premise_companion_key(companion),
        growth_key(companion),
        compact_key(companion),
    ] {
        context.storage_delete(&key).await?;
    }
    Ok(())
}

/// The keys a full history erase takes: everything this plugin keeps.
async fn erase_every_record(context: &Arc<dyn HostContext>) -> Result<()> {
    for key in context.storage_list(None).await? {
        context.storage_delete(&key).await?;
    }
    Ok(())
}

/// Removes one companion's own episodic memories, keeping the shared ones.
async fn erase_companion_memories(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<()> {
    for id in companion_memory_ids(context, companion).await? {
        context.index_delete(&id).await?;
    }
    Ok(())
}

/// Removes every episodic memory of this host, shared ones included.
async fn erase_every_memory(context: &Arc<dyn HostContext>) -> Result<()> {
    let query = IndexQuery {
        include_shared: true,
        limit: MAX_LISTED,
        ..IndexQuery::default()
    };
    for hit in context.index_search(query).await? {
        context.index_delete(&hit.id).await?;
    }
    Ok(())
}

/// The memory ids injected into a companion's last turn, if any were.
pub(crate) fn injected_ids(plugin: &MemoryPlugin, companion: &CompanionId) -> BTreeSet<String> {
    plugin.companion_state(companion).injected()
}

/// Answers a history erase or a plugin data reset.
///
/// A conversation-scoped erase of one companion takes that companion's memories
/// and its own records, and leaves the shared facts and the skills people saved
/// alone. A full history erase takes every memory this plugin made of the
/// conversation, including the shared ones, and the skills the companions
/// learned; [`EraseScope::All`] also removes the skills the person saved.
///
/// Every arm bumps the plugin's own erase epoch first, so a compaction already
/// holding these records discards its reflection instead of writing them back.
pub(crate) async fn on_history_erased(
    plugin: &MemoryPlugin,
    input: OnHistoryErasedInput,
) -> Result<()> {
    let context = plugin.context()?;
    plugin.mark_erased();
    match (input.scope, input.companion_id) {
        (EraseScope::All, _) => {
            erase_every_record(&context).await?;
            erase_every_memory(&context).await?;
            crate::skills::erase_every_skill(context.data_dir())?;
            // An erase of everything takes every companion's records, so no
            // cached prompt may outlive it, whatever the input named.
            plugin.forget_every_companion();
        }
        (EraseScope::Conversation, Some(companion)) => {
            erase_companion_records(&context, &companion).await?;
            erase_companion_memories(&context, &companion).await?;
            plugin.forget_companion(&companion);
        }
        (EraseScope::Conversation, None) => {
            erase_every_record(&context).await?;
            erase_every_memory(&context).await?;
            crate::skills::erase_conversation_skills(context.data_dir())?;
            plugin.forget_every_companion();
        }
    }
    Ok(())
}

/// Answers a companion deletion: its own memories and records go, the shared
/// facts and the saved skills stay.
pub(crate) async fn on_companion_deleted(
    plugin: &MemoryPlugin,
    input: OnCompanionDeletedInput,
) -> Result<()> {
    let context = plugin.context()?;
    plugin.mark_erased();
    erase_companion_records(&context, &input.companion_id).await?;
    erase_companion_memories(&context, &input.companion_id).await?;
    plugin.forget_companion(&input.companion_id);
    Ok(())
}
