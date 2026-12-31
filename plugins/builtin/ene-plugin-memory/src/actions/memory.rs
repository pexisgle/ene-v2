//! The `memory.v1` actions over episodic memories, the two premise memos and
//! `Growth`: paging, editing and deleting, each with its optimistic revision
//! check.

use std::sync::Arc;

use ene_domain::id::CompanionId;
use ene_domain::types::EmbeddingPurpose;
use ene_plugin_abi::actions::{
    ActionError, MemoryDeleteRequest, MemoryItem, MemoryKind, MemoryListRequest,
    MemoryListResponse, MemoryUpdateRequest,
};
use ene_plugin_abi::host::{HostContext, IndexDocument, IndexHit};

use crate::plugin::MemoryPlugin;
use crate::storage::{self, GrowthRecord, MemoryMetadata, Premise, PremiseRecord};

use super::{changed_elsewhere, check_revision, internal, within};

/// How many items one page holds when the request names no limit.
const DEFAULT_PAGE: u32 = 50;
/// The most items one page holds.
const MAX_PAGE: u32 = 200;

/// Pages, searches and filters memories, premise memos and `Growth`.
pub(super) async fn memory_list(
    context: &Arc<dyn HostContext>,
    request: MemoryListRequest,
) -> std::result::Result<MemoryListResponse, ActionError> {
    let limit = request.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE) as usize;
    let wanted = |kind: MemoryKind| request.kind.is_none_or(|asked| asked == kind);
    let mut items = Vec::new();
    if wanted(MemoryKind::Episodic) {
        items.extend(
            storage::all_memories(context, request.companion_id.as_ref())
                .await
                .map_err(internal)?
                .into_iter()
                .map(episodic_item),
        );
    }
    if wanted(MemoryKind::PremiseShared) {
        let premise = Premise::Shared;
        let record = premise.load(context).await.map_err(internal)?;
        if held(&record) {
            items.push(premise_item(&premise, &record));
        }
    }
    if wanted(MemoryKind::PremiseCompanion) {
        for companion in companions_with(
            context,
            storage::PREMISE_COMPANION_PREFIX,
            request.companion_id.as_ref(),
        )
        .await?
        {
            let premise = Premise::Companion(companion);
            let record = premise.load(context).await.map_err(internal)?;
            if held(&record) {
                items.push(premise_item(&premise, &record));
            }
        }
    }
    if wanted(MemoryKind::Growth) {
        for companion in companions_with(
            context,
            storage::GROWTH_PREFIX,
            request.companion_id.as_ref(),
        )
        .await?
        {
            let record = storage::load_growth(context, &companion)
                .await
                .map_err(internal)?;
            items.extend(
                record
                    .items
                    .iter()
                    .map(|item| growth_item(&companion, item, &record)),
            );
        }
    }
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

/// Whether a premise memo is worth a row: empty and never written is not.
fn held(record: &PremiseRecord) -> bool {
    !(record.text.trim().is_empty() && record.revision == 0)
}

/// One premise memo as the settings screen shows it.
fn premise_item(premise: &Premise, record: &PremiseRecord) -> MemoryItem {
    MemoryItem {
        id: premise.name(),
        kind: premise.kind(),
        companion_id: premise.companion_id(),
        text: record.text.clone(),
        importance: None,
        source_message_ids: Vec::new(),
        created_at: record.updated_at.clone(),
        updated_at: record.updated_at.clone(),
        revision: record.revision,
    }
}

/// One index hit as the settings screen shows it.
fn episodic_item(hit: IndexHit) -> MemoryItem {
    let metadata = storage::metadata_of(&hit.metadata);
    memory_item(hit.id, hit.companion_id, hit.text, &metadata)
}

/// One episodic memory as the settings screen shows it.
fn memory_item(
    id: String,
    companion_id: Option<CompanionId>,
    text: String,
    metadata: &MemoryMetadata,
) -> MemoryItem {
    MemoryItem {
        id,
        kind: MemoryKind::Episodic,
        companion_id,
        text,
        importance: Some(metadata.importance),
        source_message_ids: metadata.source_message_ids.clone(),
        created_at: metadata.created_at.clone(),
        updated_at: metadata.updated_at.clone(),
        revision: metadata.revision,
    }
}

/// One `Growth` tendency as the settings screen shows it.
fn growth_item(
    companion: &CompanionId,
    item: &storage::GrowthItem,
    record: &GrowthRecord,
) -> MemoryItem {
    MemoryItem {
        id: format!("{}{companion}/{}", storage::GROWTH_PREFIX, item.id),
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
    Ok(context
        .storage_list(Some(prefix))
        .await
        .map_err(internal)?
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
pub(super) async fn memory_update(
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
    if let Some(premise) = Premise::of(&request.id) {
        return update_premise(plugin, context, &request, premise).await;
    }
    if let Some(rest) = request.id.strip_prefix(storage::GROWTH_PREFIX) {
        return update_growth_item(context, &request, rest).await;
    }
    update_episodic_item(context, &request).await
}

/// Edits one premise memo, leaving the cached head alone.
pub(super) async fn update_premise(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    request: &MemoryUpdateRequest,
    premise: Premise,
) -> std::result::Result<MemoryItem, ActionError> {
    let current = premise.load(context).await.map_err(internal)?;
    check_revision(&request.id, current.revision, request.base_revision)?;
    // A premise memo is never cut to fit: the screen is asked for the whole text
    // it wants instead.
    let text = match request.text.as_deref() {
        Some(text) => within(text, "a premise memo")?,
        None => current.text.clone(),
    };
    let revision = current.revision.saturating_add(1);
    let now = storage::now_iso8601();
    // Written where the memo stands now, so a compaction that settled it in the
    // meantime is not overwritten by the screen's older copy.
    let changed = storage::change::<PremiseRecord>(context, &premise.name(), |held| {
        (held.map_or(0, |held| held.revision) == current.revision).then(|| PremiseRecord {
            text: text.clone(),
            updated_at: now.clone(),
            revision,
        })
    })
    .await
    .map_err(internal)?;
    if changed != storage::Change::Written {
        return Err(changed_elsewhere(&request.id));
    }
    let record = PremiseRecord {
        text: text.clone(),
        updated_at: now,
        revision,
    };
    // The cached head is left exactly as it was: the corrected memo rides in the
    // tail until the next compaction rebuilds the head from this record.
    plugin.carry_premise(&premise, &text);
    Ok(premise_item(&premise, &record))
}

/// Edits one `Growth` tendency, named `{companion}/{item}`.
async fn update_growth_item(
    context: &Arc<dyn HostContext>,
    request: &MemoryUpdateRequest,
    rest: &str,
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
    let text = request
        .text
        .as_deref()
        .map(|text| within(text, "a growth tendency"))
        .transpose()?;
    let now = storage::now_iso8601();
    let mut stored: Option<GrowthRecord> = None;
    // Written where the tendency stands now, so a compaction that settled it in
    // the meantime is not overwritten by the screen's older copy.
    let changed =
        storage::change::<GrowthRecord>(context, &storage::growth_key(&companion), |held| {
            let mut held = held.cloned().unwrap_or_default();
            if held.revision != record.revision {
                return None;
            }
            let at = held.items.iter().position(|item| item.id == item_id)?;
            if let Some(text) = text.as_deref() {
                held.items[at].text = text.to_owned();
            }
            held.items[at].updated_at = now.clone();
            held.updated_at = now.clone();
            held.revision = held.revision.saturating_add(1);
            stored = Some(held.clone());
            Some(held)
        })
        .await
        .map_err(internal)?;
    let Some(record) = stored.filter(|_| changed == storage::Change::Written) else {
        return Err(changed_elsewhere(&request.id));
    };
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
    let Some(mut document) = context.index_get(&request.id).await.map_err(internal)? else {
        return Err(ActionError::not_found(format!(
            "no memory `{}`",
            request.id
        )));
    };
    let mut metadata = storage::metadata_of(&document.metadata);
    check_revision(&request.id, metadata.revision, request.base_revision)?;
    if let Some(text) = request.text.as_deref() {
        let rewritten = storage::clamp_chars(text, storage::MEMORY_TEXT_BUDGET);
        if rewritten != document.text {
            // The stored vector describes words that are no longer there: it is
            // recomputed, or cleared so the full-text side ranks the memory.
            match crate::recall::embed(context, &rewritten, EmbeddingPurpose::Document).await {
                Some((vector, space)) => {
                    document.embedding = Some(vector);
                    document.embedding_space_id = Some(space);
                }
                None => {
                    document.embedding = None;
                    document.embedding_space_id = None;
                }
            }
            document.text = rewritten;
        }
    }
    if let Some(importance) = request.importance {
        metadata.importance = importance;
    }
    metadata.updated_at = storage::now_iso8601();
    metadata.revision = metadata.revision.saturating_add(1);
    let item = memory_item(
        document.id.clone(),
        document.companion_id.clone(),
        document.text.clone(),
        &metadata,
    );
    let updated = IndexDocument {
        metadata: serde_json::to_value(&metadata).map_err(internal)?,
        ..document
    };
    context.index_put(updated).await.map_err(internal)?;
    Ok(item)
}

/// Deletes one memory, premise memo or `Growth` tendency, idempotently.
pub(super) async fn memory_delete(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    request: MemoryDeleteRequest,
) -> std::result::Result<(), ActionError> {
    if let Some(premise) = Premise::of(&request.id) {
        context
            .storage_delete(&premise.name())
            .await
            .map_err(internal)?;
        // The head may not change before the next compaction, so the tail says
        // the memo is gone until then.
        plugin.carry_premise(&premise, "");
        return Ok(());
    }
    if let Some(rest) = request.id.strip_prefix(storage::GROWTH_PREFIX) {
        return remove_growth_item(context, &request.id, rest).await;
    }
    context.index_delete(&request.id).await.map_err(internal)
}

/// Removes one `Growth` tendency, named `{companion}/{item}`.
async fn remove_growth_item(
    context: &Arc<dyn HostContext>,
    id: &str,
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
        storage::Change::Contended => Err(changed_elsewhere(id)),
    }
}
