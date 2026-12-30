//! The single source of the plugin's storage layout, and the erase it owes the
//! host.
//!
//! Episodic memories live only in the host's namespaced hybrid index
//! (`HostContext::index_*`), one document per fact, with the bookkeeping the
//! recall weights need in its metadata. Everything else — the two premise
//! memos, `Growth`, `Mind`, the work-session memos and the reflection
//! bookkeeping — lives in the host's namespaced KV (`HostContext::storage_*`).
//! Nothing is kept twice, so one erase takes a fact out of the prompt, the
//! index and the settings screen at once.
//!
//! Every record here is conversation-derived, so it is written with
//! [`DataClass::Conversation`] and a history erase removes it. A background hook
//! that read a record before such an erase must not write it back, so every
//! read-modify-write goes through [`change`]: one value is written only while
//! the store still holds what the caller read, and a lost write is retried from
//! a fresh read instead of over another writer's change.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Result;
use ene_domain::id::{CompanionId, MessageId};
use ene_plugin_abi::actions::MindState;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{EraseScope, OnCompanionDeletedInput, OnHistoryErasedInput};
use ene_plugin_abi::host::{HostContext, IndexDocument, IndexHit, IndexQuery};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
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
/// The key prefix of a companion's reflection bookkeeping.
pub(crate) const REFLECTION_PREFIX: &str = "reflection/";

/// The scope a work-session environment memo takes when the call names none.
pub(crate) const DEFAULT_CONTEXT_SCOPE: &str = "default";

/// How many characters a premise memo may hold.
pub(crate) const PREMISE_BUDGET: usize = 1_500;
/// How many characters a work context memo may hold.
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
/// The importance a replaced memory is lowered to: kept as history, out of the
/// way of the memory that replaced it.
pub(crate) const SUPERSEDED_IMPORTANCE: f64 = 2.0;

/// How long an emotion holds before it fades back to the companion's own calm.
pub(crate) const EMOTION_DECAY_HOURS: f64 = 6.0;

/// How many documents one page of the index is read with.
const LIST_PAGE: usize = 200;
/// How many times a read-modify-write retries against a value another writer
/// changed under it, before it gives up and the hook answers `Err`.
const CAS_ATTEMPTS: u32 = 4;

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
    format!("{CONTEXT_PREFIX}{}", normalize_scope(scope))
}

/// The key of a companion's reflection bookkeeping.
pub(crate) fn reflection_key(companion: &CompanionId) -> String {
    format!("{REFLECTION_PREFIX}{companion}")
}

/// One work context's name in the single normal form both the memo tool and the
/// prompt use: trimmed, with the separators of a path straightened, without a
/// trailing separator, and an empty name meaning the default context.
///
/// Storing and looking up go through this one function, so a workspace path the
/// hands were told about and the same path typed into the tool cannot become two
/// memos.
pub(crate) fn normalize_scope(scope: &str) -> String {
    let straightened = scope.trim().replace('\\', "/");
    let trimmed = straightened.trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_CONTEXT_SCOPE.to_owned()
    } else {
        trimmed.to_owned()
    }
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

/// What this plugin remembers about its own reflections: how many chunks of the
/// conversation it has settled, when it first started counting them, and when
/// Slow Reflection last succeeded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReflectionState {
    #[serde(default)]
    pub(crate) compaction_count: u64,
    /// When the first chunk of this stretch was settled, so the days Slow
    /// Reflection waits can run before any of them succeeded.
    #[serde(default)]
    pub(crate) counting_since: Option<String>,
    #[serde(default)]
    pub(crate) last_reflection_at: Option<String>,
}

impl ReflectionState {
    /// The stamp the days wait from: the last Slow Reflection, or else the first
    /// settled chunk, so a companion that never reflected still grows.
    pub(crate) fn days_from(&self) -> Option<&str> {
        self.last_reflection_at
            .as_deref()
            .or(self.counting_since.as_deref())
    }
}

/// A companion's `Mind` as it is stored: the four facets, the stamp of the whole
/// record, and the stamp of the emotion alone, which fades on its own schedule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct MindRecord {
    #[serde(flatten)]
    pub(crate) state: MindState,
    /// When the emotion was last written. Empty in a record written before the
    /// emotion kept its own stamp, which then reads as the record's own.
    #[serde(default)]
    pub(crate) emotion_at: String,
}

impl MindRecord {
    /// A record holding `state`, its emotion stamped as the record is.
    pub(crate) fn new(state: MindState) -> Self {
        Self {
            emotion_at: state.updated_at.clone(),
            state,
        }
    }

    /// The stamp the emotion fades from: its own, or the record's for a record
    /// written before the emotion kept one.
    pub(crate) fn emotion_stamp(&self) -> &str {
        if self.emotion_at.is_empty() {
            &self.state.updated_at
        } else {
            &self.emotion_at
        }
    }

    /// The mind as it reads now: an emotion written more than six hours ago is
    /// gone, while relationship, tendency and interest stay as they were.
    pub(crate) fn view(&self) -> MindState {
        let mut state = self.state.clone();
        if age_hours(self.emotion_stamp()) >= EMOTION_DECAY_HOURS {
            state.emotion = String::new();
        }
        state
    }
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
    /// The ids of the memories this one replaces, when it replaces any.
    #[serde(default, deserialize_with = "one_or_many")]
    pub(crate) supersedes: Vec<String>,
    /// Whether a later memory replaced this one: kept as history, never
    /// recalled again.
    #[serde(default)]
    pub(crate) replaced: bool,
}

/// Reads a list of ids, or the single id or `null` earlier versions stored here:
/// a memory whose bookkeeping fails to parse would lose its importance and never
/// be recalled again.
fn one_or_many<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Ids {
        Many(Vec<String>),
        One(String),
    }
    Ok(match Option::<Ids>::deserialize(deserializer)? {
        Some(Ids::Many(ids)) => ids,
        Some(Ids::One(id)) => vec![id],
        None => Vec::new(),
    })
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
            supersedes: Vec::new(),
            replaced: false,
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

/// How many characters `text` holds, trimmed.
pub(crate) fn char_count(text: &str) -> usize {
    text.trim().chars().count()
}

/// Whether `text` fits a budget of `budget` characters.
pub(crate) fn fits(text: &str, budget: usize) -> bool {
    char_count(text) <= budget
}

/// `text`, trimmed to at most `budget` characters and marked when it was cut.
///
/// Only for a record whose whole point is one short line; a premise or work
/// context note is never cut this way, since half a memo reads as a wrong fact.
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

/// What one read-modify-write ended in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    /// The record now holds what the change asked for.
    Written,
    /// The change declined the record it read, and nothing was written.
    Unchanged,
    /// Every attempt lost to another writer.
    Contended,
}

/// Reads one record, changes it, and writes it back only while the store still
/// holds what it read.
///
/// `change` sees the record as it is now — `None` while it was never written —
/// and answers what to keep, or `None` to leave the record exactly as another
/// writer left it. A write another writer beat is retried from a fresh read, so
/// an edit the person makes on the settings page while a compaction is thinking
/// is never overwritten by the compaction.
pub(crate) async fn change<T>(
    context: &Arc<dyn HostContext>,
    key: &str,
    mut change: impl FnMut(Option<&T>) -> Option<T>,
) -> Result<Change>
where
    T: Serialize + DeserializeOwned,
{
    for _ in 0..CAS_ATTEMPTS {
        let held = context.storage_get(key).await?;
        let current: Option<T> = match &held {
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(record) => Some(record),
                Err(error) => {
                    tracing::warn!(%error, key, "ene.memory rewrites a record it cannot parse");
                    None
                }
            },
            None => None,
        };
        let Some(next) = change(current.as_ref()) else {
            return Ok(Change::Unchanged);
        };
        let next = serde_json::to_value(&next)?;
        if context
            .storage_compare_and_set(key, held, Some(next), DataClass::Conversation)
            .await?
        {
            return Ok(Change::Written);
        }
    }
    Ok(Change::Contended)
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

/// A companion's `Growth`.
pub(crate) async fn load_growth(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<GrowthRecord> {
    load(context, &growth_key(companion)).await
}

/// A companion's `Mind`, when it has one.
pub(crate) async fn load_mind(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<Option<MindRecord>> {
    let Some(value) = context.storage_get(&mind_key(companion)).await? else {
        return Ok(None);
    };
    match serde_json::from_value(value) {
        Ok(record) => Ok(Some(record)),
        Err(error) => {
            tracing::warn!(%error, "ene.memory reads a mind it cannot parse");
            Ok(None)
        }
    }
}

/// A companion's `Mind` as the prompt and the settings page read it, with an
/// emotion that has faded left out.
pub(crate) async fn load_mind_view(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<Option<MindState>> {
    Ok(load_mind(context, companion)
        .await?
        .map(|record| record.view()))
}

/// The `Mind` a companion has before anything was written down.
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

/// The environment memos of `scopes`, most specific first, each with the scope
/// it was written for. A scope nobody wrote is left out.
pub(crate) async fn context_memories(
    context: &Arc<dyn HostContext>,
    scopes: &[String],
) -> Result<Vec<(String, String)>> {
    let mut memos = Vec::new();
    let mut seen = BTreeSet::new();
    for scope in scopes.iter().map(|scope| normalize_scope(scope)) {
        if !seen.insert(scope.clone()) {
            continue;
        }
        let record = load_context_memory(context, &scope).await?;
        if !record.text.trim().is_empty() {
            memos.push((scope, record.text));
        }
    }
    Ok(memos)
}

/// A companion's reflection bookkeeping.
pub(crate) async fn load_reflection_state(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<ReflectionState> {
    load(context, &reflection_key(companion)).await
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

/// Reads one memory, changes its bookkeeping and writes it back.
///
/// The index has no compare-and-set of its own, so the change is made from a read
/// taken right before the write and touches only the fields `change` names: a
/// weight the person set between a compaction's read and this write stays theirs.
pub(crate) async fn change_memory(
    context: &Arc<dyn HostContext>,
    id: &str,
    change: impl FnOnce(&mut MemoryMetadata),
) -> Result<()> {
    let Some(document) = get_memory(context, id).await? else {
        return Ok(());
    };
    let mut metadata = metadata_of(&document.metadata);
    change(&mut metadata);
    metadata.revision = metadata.revision.saturating_add(1);
    let updated = IndexDocument {
        metadata: serde_json::to_value(&metadata)?,
        ..document
    };
    if let Err(error) = put_memory(context, updated).await {
        tracing::warn!(%error, "ene.memory could not update one memory's bookkeeping");
    }
    Ok(())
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
        companion_id: Some(companion.clone()),
        include_shared: true,
        text,
        embedding: vector,
        embedding_space_id: space,
        limit,
        offset: 0,
    };
    context.index_search(query).await
}

/// Every document of the index one query may see, one page at a time, so no
/// listing stops at a fixed count.
async fn paged(
    context: &Arc<dyn HostContext>,
    companion: Option<&CompanionId>,
    include_shared: bool,
) -> Result<Vec<IndexHit>> {
    let mut hits = Vec::new();
    let mut offset = 0u32;
    loop {
        let page = context
            .index_search(IndexQuery {
                companion_id: companion.cloned(),
                include_shared,
                offset,
                limit: LIST_PAGE,
                ..IndexQuery::default()
            })
            .await?;
        let read = page.len();
        hits.extend(page);
        if read < LIST_PAGE {
            return Ok(hits);
        }
        offset = offset.saturating_add(read as u32);
    }
}

/// Every episodic memory one companion may see, shared ones included; `None`
/// lists the whole host.
pub(crate) async fn all_memories(
    context: &Arc<dyn HostContext>,
    companion: Option<&CompanionId>,
) -> Result<Vec<IndexHit>> {
    paged(context, companion, true).await
}

/// Removes one companion's own claims on the premise, `Growth`, `Mind` and
/// reflection keys.
async fn erase_companion_records(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<()> {
    for key in [
        mind_key(companion),
        premise_companion_key(companion),
        growth_key(companion),
        reflection_key(companion),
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
    for hit in paged(context, Some(companion), false).await? {
        context.index_delete(&hit.id).await?;
    }
    Ok(())
}

/// Removes every episodic memory of this host, shared ones included.
async fn erase_every_memory(context: &Arc<dyn HostContext>) -> Result<()> {
    for hit in all_memories(context, None).await? {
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
