//! The standard actions the settings screen calls, and the tools the companion
//! itself calls.
//!
//! - `memory.v1` (`memory.list`, `memory.update`, `memory.delete`, `mind.get`,
//!   `mind.update`) pages and edits the episodic memories, the two premise memos
//!   and `Growth`, and reads or writes `Mind`.
//! - `skill.v1` (`skill.list`, `skill.get`, `skill.save`, `skill.delete`) lists,
//!   reads, saves and deletes `SKILL.md` documents, saving to the person's own
//!   `settings/skills/`.
//! - The `memory` tool is pinned to the dialogue head and acts for the calling
//!   companion only: the companion id comes from the call, never from the
//!   arguments, so no prompt can speak for another companion.
//! - `skill_manage` and `context_memory` belong to the hands, and keep work
//!   knowledge out of the dialogue prompt. `skill_manage` only ever writes the
//!   companion's own `skills/`: `settings/skills/` holds what the person saved
//!   from the settings screen, so the hands' tool refuses a name that is already
//!   there rather than shadowing or deleting it.
//!
//! A premise or work context memo is never cut short with an ellipsis: half a
//! memo reads as a wrong fact. An addition that would not fit answers a tool
//! error holding the current text and the limit, and asks for the whole text to be
//! rewritten instead.
//!
//! A failure the settings screen can act on answers a typed
//! [`ActionError`](ene_plugin_abi::actions::ActionError): a stale revision is
//! `ChangedElsewhere`, a missing item is `NotFound`, and a bad value names its
//! field.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use ene_domain::id::CompanionId;
use ene_domain::types::EmbeddingPurpose;
use ene_plugin_abi::actions::{
    ActionError, MemoryDeleteRequest, MemoryItem, MemoryKind, MemoryListRequest,
    MemoryListResponse, MemoryUpdateRequest, MindState, MindUpdateRequest, SkillDeleteRequest,
    SkillDocument, SkillListResponse, SkillSaveRequest, memory_actions, skill_actions,
};
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::{HostContext, IndexDocument, IndexHit, PluginToolCall};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::skills::{self, Root};
use crate::storage::{
    self, ContextMemoryRecord, GrowthItem, GrowthRecord, MemoryMetadata, MindRecord, PremiseRecord,
};
use crate::{MemoryPlugin, pending_line};

/// The name of the head's memory tool.
const MEMORY_TOOL: &str = "memory";
/// The name of the hands' skill tool.
const SKILL_TOOL: &str = "skill_manage";
/// The name of the hands' environment memo tool.
const CONTEXT_TOOL: &str = "context_memory";

/// How many items one page holds when the request names no limit.
const DEFAULT_PAGE: u32 = 50;
/// The most items one page holds.
const MAX_PAGE: u32 = 200;

/// The request of `mind.get`, which names the companion it asks about.
#[derive(Clone, Debug, Deserialize)]
struct MindGetRequest {
    companion_id: CompanionId,
}

/// The request of `skill.get`, which names the document it asks for.
#[derive(Clone, Debug, Deserialize)]
struct SkillGetRequest {
    name: String,
}

/// Runs one standard action, keeping a typed `ActionError` its meaning.
pub(crate) async fn invoke_action(
    plugin: &MemoryPlugin,
    action: &str,
    params: Value,
) -> Result<Value> {
    run_action(plugin, action, params)
        .await
        .map_err(anyhow::Error::new)
}

/// Runs one standard action.
async fn run_action(
    plugin: &MemoryPlugin,
    action: &str,
    params: Value,
) -> std::result::Result<Value, ActionError> {
    let context = host_context(plugin)?;
    match action {
        memory_actions::LIST => to_value(memory_list(&context, parse(params)?).await?),
        memory_actions::UPDATE => to_value(memory_update(plugin, &context, parse(params)?).await?),
        memory_actions::DELETE => {
            memory_delete(plugin, &context, parse(params)?).await?;
            Ok(Value::Null)
        }
        memory_actions::MIND_GET => to_value(mind_get(&context, parse(params)?).await?),
        memory_actions::MIND_UPDATE => to_value(mind_update(&context, parse(params)?).await?),
        skill_actions::LIST => to_value(SkillListResponse {
            skills: skills::summaries_of(&context).map_err(internal)?,
        }),
        skill_actions::GET => to_value(skill_get(&context, &parse(params)?)?),
        skill_actions::SAVE => to_value(skill_save(&context, &parse(params)?)?),
        skill_actions::DELETE => {
            skill_delete(&context, &parse(params)?)?;
            Ok(Value::Null)
        }
        other => Err(ActionError::not_found(format!(
            "ene.memory has no action `{other}`"
        ))),
    }
}

/// The host callback surface, as a typed action failure when it is missing.
fn host_context(plugin: &MemoryPlugin) -> std::result::Result<Arc<dyn HostContext>, ActionError> {
    plugin
        .context()
        .map_err(|error| ActionError::invalid_input(error.to_string()))
}

/// Parses one action's parameters.
fn parse<T: DeserializeOwned>(params: Value) -> std::result::Result<T, ActionError> {
    serde_json::from_value(params).map_err(|error| ActionError::invalid_input(error.to_string()))
}

/// One action's answer as JSON.
fn to_value<T: serde::Serialize>(value: T) -> std::result::Result<Value, ActionError> {
    serde_json::to_value(value).map_err(|error| ActionError::invalid_input(error.to_string()))
}

/// A failure no request field is to blame for.
fn internal(error: impl std::fmt::Display) -> ActionError {
    ActionError::invalid_input(error.to_string())
}

/// The plugin's own data directory, when the host gave it one.
fn data_dir(context: &Arc<dyn HostContext>) -> std::result::Result<&Path, ActionError> {
    context.data_dir().ok_or_else(|| {
        ActionError::invalid_input("this host gave ene.memory no data directory to keep skills in")
    })
}

/// Pages, searches and filters memories, premise memos and `Growth`.
async fn memory_list(
    context: &Arc<dyn HostContext>,
    request: MemoryListRequest,
) -> std::result::Result<MemoryListResponse, ActionError> {
    let limit = request.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE) as usize;
    let mut items = collect_items(context, &request).await?;
    if let Some(query) = request
        .query
        .as_deref()
        .map(str::trim)
        .filter(|query| !query.is_empty())
    {
        items.retain(|item| item.text.contains(query));
    }
    items.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(page(items, limit, request.cursor.as_deref()))
}

/// Every kind the request asks for.
async fn collect_items(
    context: &Arc<dyn HostContext>,
    request: &MemoryListRequest,
) -> std::result::Result<Vec<MemoryItem>, ActionError> {
    let mut items = Vec::new();
    if request.kind.is_none_or(|kind| kind == MemoryKind::Episodic) {
        items.extend(episodic_items(context, request).await?);
    }
    if request
        .kind
        .is_none_or(|kind| kind == MemoryKind::PremiseShared)
        && let Some(item) = premise_item(
            context,
            storage::PREMISE_SHARED_KEY,
            MemoryKind::PremiseShared,
            None,
        )
        .await?
    {
        items.push(item);
    }
    if request
        .kind
        .is_none_or(|kind| kind == MemoryKind::PremiseCompanion)
    {
        items.extend(premise_companion_items(context, request.companion_id.as_ref()).await?);
    }
    if request.kind.is_none_or(|kind| kind == MemoryKind::Growth) {
        items.extend(growth_items(context, request.companion_id.as_ref()).await?);
    }
    Ok(items)
}

/// The episodic memories the request asks for.
///
/// Every memory is read, page after page of the index: paging happens over the
/// merged kinds, so a cut here would silently hide memories behind the cursor.
async fn episodic_items(
    context: &Arc<dyn HostContext>,
    request: &MemoryListRequest,
) -> std::result::Result<Vec<MemoryItem>, ActionError> {
    let hits = storage::all_memories(context, request.companion_id.as_ref())
        .await
        .map_err(internal)?;
    Ok(hits.into_iter().map(episodic_item).collect())
}

/// One index hit as the settings screen shows it.
fn episodic_item(hit: IndexHit) -> MemoryItem {
    let metadata = storage::metadata_of(&hit.metadata);
    MemoryItem {
        id: hit.id,
        kind: MemoryKind::Episodic,
        companion_id: hit.companion_id,
        text: hit.text,
        importance: Some(metadata.importance),
        source_message_ids: metadata.source_message_ids,
        created_at: metadata.created_at,
        updated_at: metadata.updated_at,
        revision: metadata.revision,
    }
}

/// One premise memo as the settings screen shows it, when it holds anything.
async fn premise_item(
    context: &Arc<dyn HostContext>,
    key: &str,
    kind: MemoryKind,
    companion: Option<&CompanionId>,
) -> std::result::Result<Option<MemoryItem>, ActionError> {
    let record = storage::load_premise(context, key)
        .await
        .map_err(internal)?;
    if record.text.trim().is_empty() && record.revision == 0 {
        return Ok(None);
    }
    Ok(Some(premise_item_of(key, kind, companion, &record)))
}

/// The item one premise memo answers with.
fn premise_item_of(
    id: &str,
    kind: MemoryKind,
    companion: Option<&CompanionId>,
    record: &PremiseRecord,
) -> MemoryItem {
    MemoryItem {
        id: id.to_owned(),
        kind,
        companion_id: companion.cloned(),
        text: record.text.clone(),
        importance: None,
        source_message_ids: Vec::new(),
        created_at: record.updated_at.clone(),
        updated_at: record.updated_at.clone(),
        revision: record.revision,
    }
}

/// Every companion premise memo the request asks for.
async fn premise_companion_items(
    context: &Arc<dyn HostContext>,
    companion: Option<&CompanionId>,
) -> std::result::Result<Vec<MemoryItem>, ActionError> {
    let mut items = Vec::new();
    for companion in companions_with(context, storage::PREMISE_COMPANION_PREFIX, companion).await? {
        let key = storage::premise_companion_key(&companion);
        if let Some(item) = premise_item(
            context,
            &key,
            MemoryKind::PremiseCompanion,
            Some(&companion),
        )
        .await?
        {
            items.push(item);
        }
    }
    Ok(items)
}

/// Every `Growth` tendency the request asks for, one item each.
async fn growth_items(
    context: &Arc<dyn HostContext>,
    companion: Option<&CompanionId>,
) -> std::result::Result<Vec<MemoryItem>, ActionError> {
    let mut items = Vec::new();
    for companion in companions_with(context, storage::GROWTH_PREFIX, companion).await? {
        let record = storage::load_growth(context, &companion)
            .await
            .map_err(internal)?;
        for item in &record.items {
            items.push(growth_item(&companion, item, &record));
        }
    }
    Ok(items)
}

/// One `Growth` tendency as the settings screen shows it.
fn growth_item(
    companion: &CompanionId,
    item: &GrowthItem,
    record: &storage::GrowthRecord,
) -> MemoryItem {
    MemoryItem {
        id: format!("{}{}/{}", storage::GROWTH_PREFIX, companion, item.id),
        kind: MemoryKind::Growth,
        companion_id: Some(companion.clone()),
        text: item.text.clone(),
        importance: None,
        source_message_ids: Vec::new(),
        created_at: record.updated_at.clone(),
        updated_at: item.updated_at.clone(),
        revision: record.revision,
    }
}

/// The companions one key prefix holds, or just the one named.
async fn companions_with(
    context: &Arc<dyn HostContext>,
    prefix: &str,
    companion: Option<&CompanionId>,
) -> std::result::Result<Vec<CompanionId>, ActionError> {
    if let Some(companion) = companion {
        return Ok(vec![companion.clone()]);
    }
    let keys = context.storage_list(Some(prefix)).await.map_err(internal)?;
    Ok(keys
        .iter()
        .filter_map(|key| key.strip_prefix(prefix))
        .map(CompanionId::from)
        .collect())
}

/// One page of items, with the cursor of the next page when there is one.
fn page(items: Vec<MemoryItem>, limit: usize, cursor: Option<&str>) -> MemoryListResponse {
    let start = cursor.map_or(0, |cursor| {
        items
            .iter()
            .position(|item| item.id == cursor)
            .map_or(items.len(), |at| at + 1)
    });
    let mut page: Vec<MemoryItem> = items.into_iter().skip(start).take(limit + 1).collect();
    let next_cursor = if page.len() > limit {
        page.truncate(limit);
        page.last().map(|item| item.id.clone())
    } else {
        None
    };
    MemoryListResponse {
        items: page,
        next_cursor,
    }
}

/// Edits one memory, premise memo or `Growth` tendency.
async fn memory_update(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    request: MemoryUpdateRequest,
) -> std::result::Result<MemoryItem, ActionError> {
    if let Some(importance) = request.importance
        && !(0.0..=storage::MAX_IMPORTANCE).contains(&importance)
    {
        return Err(ActionError::invalid(
            "importance",
            format!(
                "importance must be between 0 and {}: {importance}",
                storage::MAX_IMPORTANCE
            ),
        ));
    }
    let id = request.id.as_str();
    if id == storage::PREMISE_SHARED_KEY {
        return update_premise_item(plugin, context, &request, None).await;
    }
    if let Some(companion) = id.strip_prefix(storage::PREMISE_COMPANION_PREFIX) {
        return update_premise_item(
            plugin,
            context,
            &request,
            Some(&CompanionId::from(companion)),
        )
        .await;
    }
    if let Some(rest) = id.strip_prefix(storage::GROWTH_PREFIX) {
        return update_growth_item(context, rest, &request).await;
    }
    update_episodic_item(context, &request).await
}

/// Edits the premise memo the id names, leaving the cached head alone.
async fn update_premise_item(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    request: &MemoryUpdateRequest,
    companion: Option<&CompanionId>,
) -> std::result::Result<MemoryItem, ActionError> {
    let current = storage::load_premise(context, &request.id)
        .await
        .map_err(internal)?;
    check_revision(&request.id, current.revision, request.base_revision)?;
    let text = match request.text.as_deref() {
        Some(text) => {
            // A premise memo is never cut to fit: the screen is asked for the
            // whole text it wants instead.
            if !storage::fits(text, storage::PREMISE_BUDGET) {
                return Err(ActionError::invalid(
                    "text",
                    format!(
                        "a premise memo holds at most {} characters: {}",
                        storage::PREMISE_BUDGET,
                        storage::char_count(text)
                    ),
                ));
            }
            text.trim().to_owned()
        }
        None => current.text.clone(),
    };
    let revision = current.revision;
    let now = storage::now_iso8601();
    // Written where the memo stands now, so a compaction that settled it in the
    // meantime is not overwritten by the screen's older copy.
    let changed = storage::change::<PremiseRecord>(context, &request.id, |held| {
        let held = held.cloned().unwrap_or_default();
        if held.revision != revision {
            return None;
        }
        Some(PremiseRecord {
            text: text.clone(),
            updated_at: now.clone(),
            revision: revision.saturating_add(1),
        })
    })
    .await
    .map_err(internal)?;
    let written = match changed {
        storage::Change::Written => current.revision.saturating_add(1),
        storage::Change::Unchanged | storage::Change::Contended => {
            return Err(ActionError::changed_elsewhere(format!(
                "`{}` changed while it was being saved",
                request.id
            )));
        }
    };
    let record = PremiseRecord {
        text,
        updated_at: now,
        revision: written,
    };
    // The cached head is left exactly as it was: the corrected memo rides in the
    // tail until the next compaction rebuilds the head from this record.
    let label = if companion.is_some() {
        "この子との前提"
    } else {
        "利用者の前提（共通）"
    };
    let line = pending_line(label, &record.text);
    match companion {
        Some(companion) => {
            plugin.update_companion(companion, |state| state.set_pending_companion(Some(line)));
        }
        None => {
            plugin.update_every_companion(|state| state.set_pending_shared(Some(line.clone())));
        }
    }
    let kind = if companion.is_some() {
        MemoryKind::PremiseCompanion
    } else {
        MemoryKind::PremiseShared
    };
    Ok(premise_item_of(&request.id, kind, companion, &record))
}

/// Edits one `Growth` tendency, named `growth/{companion}/{item}`.
async fn update_growth_item(
    context: &Arc<dyn HostContext>,
    rest: &str,
    request: &MemoryUpdateRequest,
) -> std::result::Result<MemoryItem, ActionError> {
    let missing = || ActionError::not_found(format!("no growth item `{}`", request.id));
    let (companion, item_id) = rest.split_once('/').ok_or_else(missing)?;
    let companion = CompanionId::from(companion);
    let record = storage::load_growth(context, &companion)
        .await
        .map_err(internal)?;
    check_revision(&request.id, record.revision, request.base_revision)?;
    if !record.items.iter().any(|item| item.id == item_id) {
        return Err(missing());
    }
    if let Some(text) = request.text.as_deref()
        && !storage::fits(text, storage::PREMISE_BUDGET)
    {
        return Err(ActionError::invalid(
            "text",
            format!(
                "a growth tendency holds at most {} characters: {}",
                storage::PREMISE_BUDGET,
                storage::char_count(text)
            ),
        ));
    }
    let revision = record.revision;
    let text = request.text.as_deref().map(|text| text.trim().to_owned());
    let now = storage::now_iso8601();
    let mut stored: Option<GrowthRecord> = None;
    // Written where the tendency stands now, so a compaction that settled it in
    // the meantime is not overwritten by the screen's older copy.
    let changed =
        storage::change::<GrowthRecord>(context, &storage::growth_key(&companion), |held| {
            let mut held = held.cloned().unwrap_or_default();
            if held.revision != revision {
                return None;
            }
            let position = held.items.iter().position(|item| item.id == item_id)?;
            if let Some(text) = text.as_deref() {
                held.items[position].text = text.to_owned();
            }
            held.items[position].updated_at = now.clone();
            held.updated_at = now.clone();
            held.revision = held.revision.saturating_add(1);
            stored = Some(held.clone());
            Some(held)
        })
        .await
        .map_err(internal)?;
    if changed != storage::Change::Written {
        return Err(ActionError::changed_elsewhere(format!(
            "`{}` changed while it was being saved",
            request.id
        )));
    }
    let record = stored.ok_or_else(|| internal("a growth write answered without a record"))?;
    let item = record
        .items
        .iter()
        .find(|item| item.id == item_id)
        .ok_or_else(missing)?;
    Ok(growth_item(&companion, item, &record))
}

/// Edits one episodic memory, keeping its source messages and, while its text is
/// unchanged, its embedding.
async fn update_episodic_item(
    context: &Arc<dyn HostContext>,
    request: &MemoryUpdateRequest,
) -> std::result::Result<MemoryItem, ActionError> {
    let Some(document) = storage::get_memory(context, &request.id)
        .await
        .map_err(internal)?
    else {
        return Err(ActionError::not_found(format!(
            "no memory `{}`",
            request.id
        )));
    };
    let mut document = document;
    let mut metadata = storage::metadata_of(&document.metadata);
    check_revision(&request.id, metadata.revision, request.base_revision)?;
    if let Some(text) = request.text.as_deref() {
        let rewritten = storage::clamp_chars(text, storage::MEMORY_TEXT_BUDGET);
        if rewritten != document.text {
            reembed(context, &mut document, &rewritten).await;
        }
    }
    if let Some(importance) = request.importance {
        metadata.importance = importance;
    }
    metadata.updated_at = storage::now_iso8601();
    metadata.revision = metadata.revision.saturating_add(1);
    let item = MemoryItem {
        id: document.id.clone(),
        kind: MemoryKind::Episodic,
        companion_id: document.companion_id.clone(),
        text: document.text.clone(),
        importance: Some(metadata.importance),
        source_message_ids: metadata.source_message_ids.clone(),
        created_at: metadata.created_at.clone(),
        updated_at: metadata.updated_at.clone(),
        revision: metadata.revision,
    };
    let updated = IndexDocument {
        metadata: serde_json::to_value(&metadata).map_err(internal)?,
        ..document
    };
    storage::put_memory(context, updated)
        .await
        .map_err(internal)?;
    Ok(item)
}

/// Rewrites a memory's text and takes its vector with it: the stored one
/// describes words that are no longer there, so it is recomputed, or cleared so
/// the full-text side ranks the memory instead of a stale vector.
async fn reembed(context: &Arc<dyn HostContext>, document: &mut IndexDocument, text: &str) {
    match crate::recall::embed(context, text, EmbeddingPurpose::Document).await {
        Some((vector, space)) => {
            document.embedding = Some(vector);
            document.embedding_space_id = Some(space);
        }
        None => {
            document.embedding = None;
            document.embedding_space_id = None;
        }
    }
    document.text = text.to_owned();
}

/// The caller's revision check: a stale one loses to the person's own edit.
fn check_revision(
    id: &str,
    current: u64,
    base: Option<u64>,
) -> std::result::Result<(), ActionError> {
    if let Some(base) = base
        && base != current
    {
        return Err(ActionError::changed_elsewhere(format!(
            "`{id}` is at revision {current}, not {base}"
        )));
    }
    Ok(())
}

/// Deletes one memory, premise memo or `Growth` tendency, idempotently.
async fn memory_delete(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    request: MemoryDeleteRequest,
) -> std::result::Result<(), ActionError> {
    let id = request.id.as_str();
    if id == storage::PREMISE_SHARED_KEY {
        context.storage_delete(id).await.map_err(internal)?;
        // The head may not change before the next compaction, so the tail says
        // the memo is gone until then.
        let line = pending_line("利用者の前提（共通）", "");
        plugin.update_every_companion(|state| state.set_pending_shared(Some(line.clone())));
        return Ok(());
    }
    if let Some(companion) = id.strip_prefix(storage::PREMISE_COMPANION_PREFIX) {
        context.storage_delete(id).await.map_err(internal)?;
        let companion = CompanionId::from(companion);
        let line = pending_line("この子との前提", "");
        plugin.update_companion(&companion, |state| state.set_pending_companion(Some(line)));
        return Ok(());
    }
    if let Some(rest) = id.strip_prefix(storage::GROWTH_PREFIX) {
        return remove_growth_item(context, rest).await;
    }
    storage::delete_memory(context, id).await.map_err(internal)
}

/// Removes one `Growth` tendency, named `{companion}/{item}`.
async fn remove_growth_item(
    context: &Arc<dyn HostContext>,
    rest: &str,
) -> std::result::Result<(), ActionError> {
    let Some((companion, item_id)) = rest.split_once('/') else {
        return Ok(());
    };
    let companion = CompanionId::from(companion);
    let changed =
        storage::change::<GrowthRecord>(context, &storage::growth_key(&companion), |held| {
            let mut held = held.cloned().unwrap_or_default();
            let before = held.items.len();
            held.items.retain(|item| item.id != item_id);
            if held.items.len() == before {
                return None;
            }
            held.revision = held.revision.saturating_add(1);
            held.updated_at = storage::now_iso8601();
            Some(held)
        })
        .await
        .map_err(internal)?;
    // A tendency already gone, or never there, is what the screen wanted.
    match changed {
        storage::Change::Written | storage::Change::Unchanged => Ok(()),
        storage::Change::Contended => {
            let id = format!("{}{companion}/{item_id}", storage::GROWTH_PREFIX);
            Err(ActionError::changed_elsewhere(format!(
                "`{id}` changed while it was being saved"
            )))
        }
    }
}

/// Reads a companion's `Mind` as it reads right now: only what is stored, with an
/// emotion that has faded left out and never one made up.
async fn mind_get(
    context: &Arc<dyn HostContext>,
    request: MindGetRequest,
) -> std::result::Result<MindState, ActionError> {
    Ok(storage::load_mind_view(context, &request.companion_id)
        .await
        .map_err(internal)?
        .unwrap_or_else(|| storage::empty_mind(&request.companion_id)))
}

/// Writes a companion's `Mind`, refused when the caller read a stale revision.
///
/// A facet the request leaves out stays as it is, and an empty one clears it. The
/// emotion keeps its own stamp: saving the page without touching the emotion
/// neither revives one that has faded nor restarts its clock.
async fn mind_update(
    context: &Arc<dyn HostContext>,
    request: MindUpdateRequest,
) -> std::result::Result<MindState, ActionError> {
    let companion = request.companion_id.clone();
    let key = storage::mind_key(&companion);
    let mut stale = None;
    let now = storage::now_iso8601();
    let written = storage::change::<MindRecord>(context, &key, |current| {
        let base = current.map_or_else(
            || storage::empty_mind(&companion),
            |record| record.state.clone(),
        );
        if base.revision != request.base_revision {
            stale = Some(base.revision);
            return None;
        }
        let emotion = pick_text(request.emotion.clone(), base.emotion.clone());
        let state = MindState {
            companion_id: companion.clone(),
            emotion: emotion.clone(),
            relationship: pick_text(request.relationship.clone(), base.relationship.clone()),
            tendency: pick_text(request.tendency.clone(), base.tendency.clone()),
            interest: pick_text(request.interest.clone(), base.interest.clone()),
            revision: base.revision.saturating_add(1),
            updated_at: now.clone(),
        };
        let mut record = MindRecord::new(state);
        if emotion == base.emotion {
            record.emotion_at =
                current.map_or_default(|previous| previous.emotion_stamp().to_owned());
        }
        Some(record)
    })
    .await
    .map_err(internal)?;
    if let Some(revision) = stale {
        return Err(ActionError::changed_elsewhere(format!(
            "the mind of `{companion}` is at revision {revision}, not {}",
            request.base_revision
        )));
    }
    if written != storage::Change::Written {
        return Err(ActionError::changed_elsewhere(format!(
            "the mind of `{companion}` kept changing while it was written"
        )));
    }
    Ok(storage::load_mind_view(context, &companion)
        .await
        .map_err(internal)?
        .unwrap_or_else(|| storage::empty_mind(&companion)))
}

/// One facet an edit named, or the one already there: an empty string clears the
/// facet, while an absent one preserves it.
fn pick_text(patch: Option<String>, current: String) -> String {
    match patch {
        Some(text) if text.trim().is_empty() => String::new(),
        Some(text) => text.trim().to_owned(),
        None => current,
    }
}

/// Reads one `SKILL.md`, the person's own copy first.
fn skill_get(
    context: &Arc<dyn HostContext>,
    request: &SkillGetRequest,
) -> std::result::Result<SkillDocument, ActionError> {
    let dir = data_dir(context)?;
    skills::read(dir, &request.name)
        .map_err(internal)?
        .ok_or_else(|| ActionError::not_found(format!("no skill `{}`", request.name)))
}

/// Saves one `SKILL.md` into the person's own skills.
fn skill_save(
    context: &Arc<dyn HostContext>,
    request: &SkillSaveRequest,
) -> std::result::Result<SkillDocument, ActionError> {
    let dir = data_dir(context)?;
    skills::save(dir, Root::Settings, request).map_err(|error| {
        ActionError::invalid(
            "name",
            format!("the skill `{}` cannot be saved: {error}", request.name),
        )
    })
}

/// Deletes one `SKILL.md` from both directories.
fn skill_delete(
    context: &Arc<dyn HostContext>,
    request: &SkillDeleteRequest,
) -> std::result::Result<(), ActionError> {
    let dir = data_dir(context)?;
    skills::delete(dir, &request.name).map_err(|error| {
        ActionError::invalid(
            "name",
            format!("the skill `{}` cannot be deleted: {error}", request.name),
        )
    })
}

/// Runs one of the plugin's own tools.
pub(crate) async fn call_tool(
    plugin: &MemoryPlugin,
    call: PluginToolCall,
) -> Result<ToolCallOutput> {
    match call.name.as_str() {
        MEMORY_TOOL => memory_tool(plugin, call).await,
        SKILL_TOOL => skill_tool(plugin, call).await,
        CONTEXT_TOOL => context_tool(plugin, call).await,
        other => Ok(error_output(format!("ene.memory has no tool `{other}`"))),
    }
}

/// The head's memory tool: it acts for the calling companion only.
async fn memory_tool(plugin: &MemoryPlugin, call: PluginToolCall) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let Some(companion) = call.companion_id.clone() else {
        return Ok(error_output(
            "どのコンパニオンの記憶か分からないため、この操作はできません。",
        ));
    };
    let action = argument(&call.arguments, "action").unwrap_or_default();
    match action.as_str() {
        "remember" => remember(plugin, &context, &companion, &call.arguments).await,
        "search" => search(&context, &companion, &call.arguments).await,
        "update_premise" => {
            update_premise_tool(plugin, &context, &companion, &call.arguments).await
        }
        "set_importance" => set_importance(&context, &companion, &call.arguments).await,
        other => Ok(error_output(format!("未知の操作です: {other}"))),
    }
}

/// Stores one memory the companion was asked to keep.
async fn remember(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: &Value,
) -> Result<ToolCallOutput> {
    let Some(text) = argument(args, "text") else {
        return Ok(error_output("覚えておく内容がありません。"));
    };
    let wants_shared = argument(args, "scope").as_deref() == Some("shared");
    let shared = wants_shared && plugin.settings().shared_policy.shares();
    if wants_shared && !shared {
        tracing::debug!(%companion, "ene.memory keeps a shared memory with its companion");
    }
    let importance = number(args, "importance")
        .unwrap_or(storage::DEFAULT_IMPORTANCE)
        .clamp(0.0, storage::MAX_IMPORTANCE);
    let id = uuid::Uuid::now_v7().to_string();
    let metadata = MemoryMetadata::fresh(importance, Vec::new(), &storage::now_iso8601());
    let embedding = crate::recall::embed(context, &text, EmbeddingPurpose::Document).await;
    let owner = if shared {
        None
    } else {
        Some(companion.clone())
    };
    let document = storage::memory_document(
        &id,
        owner,
        &storage::clamp_chars(&text, storage::MEMORY_TEXT_BUDGET),
        &metadata,
        embedding,
    )?;
    storage::put_memory(context, document).await?;
    let scope = if shared {
        "、仲間とも分け合います"
    } else {
        ""
    };
    Ok(text_output(format!("覚えました（{id}{scope}）。")))
}

/// Searches the companion's memories for one topic.
async fn search(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: &Value,
) -> Result<ToolCallOutput> {
    let Some(query) = argument(args, "query") else {
        return Ok(error_output("思い出したい話題がありません。"));
    };
    let limit = number(args, "limit").map_or(5, |value| value.clamp(1.0, 20.0) as usize);
    let embedding = crate::recall::embed(context, &query, EmbeddingPurpose::Query).await;
    let hits = storage::search_memories(
        context,
        companion,
        Some(query),
        embedding,
        limit.saturating_mul(2),
    )
    .await?;
    if hits.is_empty() {
        return Ok(text_output("ぴったり合う思い出は見つかりませんでした。"));
    }
    let mut text = String::from("思い出したこと:\n");
    for hit in hits.iter().take(limit) {
        text.push_str("- ");
        text.push_str(hit.text.trim());
        text.push('\n');
    }
    Ok(text_output(text))
}

/// Rewrites a premise memo on the spot, leaving the cached head alone.
async fn update_premise_tool(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: &Value,
) -> Result<ToolCallOutput> {
    let Some(text) = argument(args, "text") else {
        return Ok(error_output("新しい前提メモの全体（text）がありません。"));
    };
    let shared = argument(args, "scope").as_deref() == Some("shared");
    // The shared memo is what the companions of this host live by, so the
    // person's `shared_policy` decides whether a companion may write it at all.
    if shared && !plugin.settings().shared_policy.shares() {
        return Ok(error_output(
            "いまは仲間と共有しない設定なので、共通の前提メモは書き換えられません。",
        ));
    }
    let key = if shared {
        storage::PREMISE_SHARED_KEY.to_owned()
    } else {
        storage::premise_companion_key(companion)
    };
    let current = storage::load_premise(context, &key).await?;
    if !storage::fits(&text, storage::PREMISE_BUDGET) {
        return Ok(overflow_output(
            "前提メモ",
            &current.text,
            storage::PREMISE_BUDGET,
            "action: update_premise の text に、全体を書き直した本文",
        ));
    }
    let text = text.trim().to_owned();
    let now = storage::now_iso8601();
    let written = storage::change::<PremiseRecord>(context, &key, |held| {
        Some(PremiseRecord {
            text: text.clone(),
            updated_at: now.clone(),
            revision: held.map_or(0, |held| held.revision).saturating_add(1),
        })
    })
    .await?;
    if written != storage::Change::Written {
        return Ok(error_output(
            "前提メモはほかの書き込みと重なりました。少し置いて、もう一度書き直してください。",
        ));
    }
    let label = if shared {
        "利用者の前提（共通）"
    } else {
        "この子との前提"
    };
    let line = pending_line(label, &text);
    if shared {
        plugin.update_every_companion(|state| state.set_pending_shared(Some(line.clone())));
    } else {
        plugin.update_companion(companion, |state| state.set_pending_companion(Some(line)));
    }
    Ok(text_output(
        "前提メモを書き換えました。先頭のメモは次の会話圧縮で入れ替え、いまは今回の末尾で補います。",
    ))
}

/// Changes how much one memory matters: only a memory the calling companion
/// owns, or a shared one, since another companion's private memory is not its
/// to weigh.
async fn set_importance(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    args: &Value,
) -> Result<ToolCallOutput> {
    let Some(id) = argument(args, "memory_id") else {
        return Ok(error_output("どの記憶か（memory_id）がありません。"));
    };
    let Some(importance) = number(args, "importance") else {
        return Ok(error_output("新しい大切さ（importance）がありません。"));
    };
    if !(0.0..=storage::MAX_IMPORTANCE).contains(&importance) {
        return Ok(error_output(format!(
            "大切さは 0 から {} までで指定します。",
            storage::MAX_IMPORTANCE
        )));
    }
    let Some(document) = storage::get_memory(context, &id).await? else {
        return Ok(error_output("その記憶は見つかりませんでした。"));
    };
    if document
        .companion_id
        .as_ref()
        .is_some_and(|owner| owner != companion)
    {
        return Ok(error_output(
            "その記憶は別のコンパニオンのものなので、大切さは変えられません。",
        ));
    }
    let mut metadata = storage::metadata_of(&document.metadata);
    metadata.importance = importance;
    metadata.updated_at = storage::now_iso8601();
    metadata.revision = metadata.revision.saturating_add(1);
    let updated = IndexDocument {
        metadata: serde_json::to_value(&metadata)?,
        ..document
    };
    storage::put_memory(context, updated).await?;
    Ok(text_output(format!("大切さを {importance} に変えました。")))
}

/// The hands' `SKILL.md` tool: the companion's own learned procedures.
async fn skill_tool(plugin: &MemoryPlugin, call: PluginToolCall) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let Ok(dir) = data_dir(&context) else {
        return Ok(error_output(
            "このホストは作業用のデータ領域を渡していないため、スキルを残せません。",
        ));
    };
    let args = &call.arguments;
    let action = argument(args, "action").unwrap_or_default();
    match action.as_str() {
        "create" => create_skill(dir, args),
        "patch" => patch_skill(dir, args),
        "delete" => delete_skill(dir, args),
        "read" => read_skill(dir, args),
        other => Ok(error_output(format!("未知の操作です: {other}"))),
    }
}

/// Creates or overwrites one learned skill, never one of the person's own.
fn create_skill(dir: &Path, args: &Value) -> Result<ToolCallOutput> {
    let Some(name) = argument(args, "name") else {
        return Ok(error_output("スキルの名前がありません。"));
    };
    // `settings/skills/` belongs to the person: a companion that wrote the same
    // name there would only shadow their document.
    if saved_skill(dir, &name)?.is_some() {
        return Ok(error_output(
            "このスキル名は利用者が設定で登録しているため変更できません。",
        ));
    }
    let request = SkillSaveRequest {
        name,
        description: argument(args, "description"),
        context: argument(args, "context"),
        body: argument(args, "body").unwrap_or_default(),
    };
    let document = skills::save(dir, Root::Conversation, &request)?;
    Ok(text_output(format!(
        "スキル `{}` を残しました。",
        document.name
    )))
}

/// Rewrites part of one learned skill's body.
fn patch_skill(dir: &Path, args: &Value) -> Result<ToolCallOutput> {
    let Some(name) = argument(args, "name") else {
        return Ok(error_output("スキルの名前がありません。"));
    };
    let (Some(old_text), Some(new_text)) = (argument(args, "old_text"), argument(args, "new_text"))
    else {
        return Ok(error_output(
            "置き換える今の文（old_text）と、置き換えたあとの文（new_text）が要ります。",
        ));
    };
    let Some(document) = skills::read_from(dir, Root::Conversation, &name)? else {
        return Ok(error_output(if saved_skill(dir, &name)?.is_some() {
            format!(
                "スキル `{name}` は利用者が設定で登録しているため、ここからは直せません。設定画面から編集してください。"
            )
        } else {
            format!("スキル `{name}` はまだありません。create で作ってください。")
        }));
    };
    if !document.body.contains(&old_text) {
        return Ok(error_output("その文は本文に見つかりませんでした。"));
    }
    let request = SkillSaveRequest {
        name,
        description: document.description,
        context: document.context,
        body: document.body.replace(&old_text, &new_text),
    };
    let saved = skills::save(dir, Root::Conversation, &request)?;
    Ok(text_output(format!(
        "スキル `{}` を更新しました。",
        saved.name
    )))
}

/// Deletes one learned skill, leaving the person's own document standing.
fn delete_skill(dir: &Path, args: &Value) -> Result<ToolCallOutput> {
    let Some(name) = argument(args, "name") else {
        return Ok(error_output("スキルの名前がありません。"));
    };
    if skills::read_from(dir, Root::Conversation, &name)?.is_none() {
        return Ok(if saved_skill(dir, &name)?.is_some() {
            error_output(format!(
                "スキル `{name}` は利用者が設定で登録しているため、設定画面から削除してください。"
            ))
        } else {
            text_output(format!("スキル `{name}` はまだありません。"))
        });
    }
    skills::delete_from(dir, Root::Conversation, &name)?;
    Ok(text_output(format!("スキル `{name}` を消しました。")))
}

/// Reads one skill's body, the person's own copy first.
fn read_skill(dir: &Path, args: &Value) -> Result<ToolCallOutput> {
    let Some(name) = argument(args, "name") else {
        return Ok(error_output("スキルの名前がありません。"));
    };
    match skills::read(dir, &name)? {
        Some(document) => Ok(text_output(document.body)),
        None => Ok(error_output(format!("スキル `{name}` はまだありません。"))),
    }
}

/// Whether the person saved a skill of this name in `settings/skills/`.
fn saved_skill(dir: &Path, name: &str) -> Result<Option<SkillDocument>> {
    skills::read_from(dir, Root::Settings, name)
}

/// The hands' environment memo tool: about 2,000 characters per work context,
/// never cut short.
async fn context_tool(plugin: &MemoryPlugin, call: PluginToolCall) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let args = &call.arguments;
    let action = argument(args, "action").unwrap_or_default();
    // One normal form for the scope, so the memo a session is shown is the memo
    // the hands wrote, whatever separators the two wrote it with.
    let scope = storage::normalize_scope(&argument(args, "scope").unwrap_or_default());
    let record = storage::load_context_memory(&context, &scope).await?;
    match action.as_str() {
        "get" => Ok(text_output(if record.text.trim().is_empty() {
            "まだ何も残っていません。".to_owned()
        } else {
            record.text
        })),
        "add" => {
            let Some(text) = argument(args, "text") else {
                return Ok(error_output("追記する文がありません。"));
            };
            let combined = if record.text.trim().is_empty() {
                text
            } else {
                format!("{}\n{text}", record.text.trim_end())
            };
            if !storage::fits(&combined, storage::CONTEXT_BUDGET) {
                return Ok(overflow_output(
                    "作業先の環境メモ",
                    &record.text,
                    storage::CONTEXT_BUDGET,
                    "action: replace の old_text にいまの本文、new_text に書き直した全体",
                ));
            }
            save_context(&context, &scope, &record.text, &combined).await
        }
        "replace" => {
            let (Some(old_text), Some(new_text)) =
                (argument(args, "old_text"), argument(args, "new_text"))
            else {
                return Ok(error_output(
                    "置き換える今の文（old_text）と、置き換えたあとの文（new_text）が要ります。",
                ));
            };
            if !record.text.contains(&old_text) {
                return Ok(error_output("その文は環境メモに見つかりませんでした。"));
            }
            let updated = record.text.replace(&old_text, &new_text);
            if !storage::fits(&updated, storage::CONTEXT_BUDGET) {
                return Ok(overflow_output(
                    "作業先の環境メモ",
                    &record.text,
                    storage::CONTEXT_BUDGET,
                    "action: replace の old_text にいまの本文、new_text に書き直した全体",
                ));
            }
            save_context(&context, &scope, &record.text, &updated).await
        }
        "remove" => {
            let Some(old_text) = argument(args, "old_text") else {
                return Ok(error_output("消す文（old_text）がありません。"));
            };
            if !record.text.contains(&old_text) {
                return Ok(error_output("その文は環境メモに見つかりませんでした。"));
            }
            let updated = record.text.replace(&old_text, "");
            save_context(&context, &scope, &record.text, &updated).await
        }
        other => Ok(error_output(format!("未知の操作です: {other}"))),
    }
}

/// Writes one work context's environment memo, losing to a write that landed
/// between the read and this call instead of overwriting it.
async fn save_context(
    context: &Arc<dyn HostContext>,
    scope: &str,
    read: &str,
    text: &str,
) -> Result<ToolCallOutput> {
    let changed =
        storage::change::<ContextMemoryRecord>(context, &storage::context_key(scope), |held| {
            if held.map_or("", |held| held.text.as_str()) != read {
                return None;
            }
            Some(ContextMemoryRecord {
                text: text.trim().to_owned(),
                updated_at: storage::now_iso8601(),
            })
        })
        .await?;
    if changed != storage::Change::Written {
        return Ok(error_output(format!(
            "作業先の環境メモ（{scope}）はほかの書き込みと重なりました。読み直して、もう一度どうぞ。"
        )));
    }
    Ok(text_output(format!(
        "作業先の環境メモ（{scope}）を更新しました。"
    )))
}

/// The answer an addition that would overflow its memo gets: the whole current
/// text, the limit, and the call that replaces all of it.
fn overflow_output(label: &str, current: &str, limit: usize, rewrite_with: &str) -> ToolCallOutput {
    error_output(format!(
        "{label}は {limit} 文字までです。途中で切らずに書き直すため、いまの本文を次に示します。\
全体を {limit} 文字以内に書き直し、{rewrite_with} で置き換えてください。\n---\n{}\n---",
        current.trim()
    ))
}

/// One string argument of a tool call.
fn argument(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// One number argument of a tool call.
fn number(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

/// A tool answer that says what happened.
fn text_output(text: impl Into<String>) -> ToolCallOutput {
    ToolCallOutput {
        text: text.into(),
        is_error: false,
        blob_ids: Vec::new(),
    }
}

/// A tool answer that says why nothing happened.
fn error_output(text: impl Into<String>) -> ToolCallOutput {
    ToolCallOutput {
        text: text.into(),
        is_error: true,
        blob_ids: Vec::new(),
    }
}
