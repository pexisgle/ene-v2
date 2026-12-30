//! The standard actions the settings screen calls, and the tools the companion
//! itself calls.
//!
//! `memory.v1` pages and edits the episodic memories, the two premise memos and
//! `Growth`, and reads or writes `Mind`; `skill.v1` does the same for `SKILL.md`
//! documents, saving to the person's own `settings/skills/`.
//!
//! The `memory` tool is pinned to the dialogue head and acts for the calling
//! companion only, since the companion id comes from the call and never from the
//! arguments. `skill_manage` and `context_memory` belong to the hands and never
//! write the person's own skills. A premise or environment memo is never cut
//! short with an ellipsis — half a memo reads as a wrong fact — so an addition
//! that would not fit hands the whole current text back with the limit.
//!
//! A failure the settings screen can act on answers a typed `ActionError`: a
//! stale revision is `ChangedElsewhere`, a missing item is `NotFound`, and a bad
//! value names its field.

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

use crate::MemoryPlugin;
use crate::skills::{self, Root};
use crate::storage::{
    self, ContextMemoryRecord, GrowthRecord, MemoryMetadata, MindRecord, Premise, PremiseRecord,
};

/// The name of the head's memory tool.
const MEMORY_TOOL: &str = "memory";
/// The name of the hands' skill tool.
const SKILL_TOOL: &str = "skill_manage";
/// The name of the hands' environment memo tool.
const CONTEXT_TOOL: &str = "context_memory";
/// What the work context memo is called in the answers it gives.
const CONTEXT_LABEL: &str = "作業先の環境メモ";
/// How the hands rewrite a memo that would overflow.
const CONTEXT_REWRITE: &str = "action: replace の old_text にいまの本文、new_text に書き直した全体";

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

/// One action's typed answer.
type Answered = std::result::Result<Value, ActionError>;

/// Runs one standard action.
async fn run_action(plugin: &MemoryPlugin, action: &str, params: Value) -> Answered {
    let context = plugin.context().map_err(internal)?;
    match action {
        memory_actions::LIST => answer(memory_list(&context, from(params)?).await?),
        memory_actions::UPDATE => answer(memory_update(plugin, &context, from(params)?).await?),
        memory_actions::DELETE => {
            memory_delete(plugin, &context, from(params)?).await?;
            Ok(Value::Null)
        }
        memory_actions::MIND_GET => answer(mind_get(&context, from(params)?).await?),
        memory_actions::MIND_UPDATE => answer(mind_update(&context, from(params)?).await?),
        skill_actions::LIST => {
            let skills = skills::listed(context.data_dir()).map_err(internal)?;
            answer(SkillListResponse { skills })
        }
        skill_actions::GET => answer(skill_get(&context, &from(params)?)?),
        skill_actions::SAVE => answer(skill_save(&context, &from(params)?)?),
        skill_actions::DELETE => {
            skill_delete(&context, &from(params)?)?;
            Ok(Value::Null)
        }
        other => Err(ActionError::not_found(format!(
            "ene.memory has no action `{other}`"
        ))),
    }
}

/// Parses one action's parameters.
fn from<T: DeserializeOwned>(params: Value) -> std::result::Result<T, ActionError> {
    serde_json::from_value(params).map_err(internal)
}

/// One action's answer as JSON.
fn answer<T: serde::Serialize>(value: T) -> Answered {
    serde_json::to_value(value).map_err(internal)
}

/// A failure no request field is to blame for.
fn internal(error: impl std::fmt::Display) -> ActionError {
    ActionError::invalid_input(error.to_string())
}

/// The write that landed under this one wins: the screen reads the item again.
fn changed_elsewhere(id: &str) -> ActionError {
    ActionError::changed_elsewhere(format!("`{id}` changed while it was being saved"))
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

/// One bounded text, trimmed, or the typed refusal the screen acts on.
fn within(text: &str, what: &str) -> std::result::Result<String, ActionError> {
    if storage::fits(text, storage::PREMISE_BUDGET) {
        return Ok(text.trim().to_owned());
    }
    Err(ActionError::invalid(
        "text",
        format!(
            "{what} holds at most {} characters: {}",
            storage::PREMISE_BUDGET,
            storage::char_count(text)
        ),
    ))
}

/// Pages, searches and filters memories, premise memos and `Growth`.
async fn memory_list(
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
    if let Some(premise) = Premise::of(&request.id) {
        return update_premise(plugin, context, &request, premise).await;
    }
    if let Some(rest) = request.id.strip_prefix(storage::GROWTH_PREFIX) {
        return update_growth_item(context, &request, rest).await;
    }
    update_episodic_item(context, &request).await
}

/// Edits one premise memo, leaving the cached head alone.
async fn update_premise(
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
async fn memory_delete(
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

/// Reads a companion's `Mind` as it reads right now: only what is stored, with an
/// emotion that has faded left out and never one made up.
async fn mind_get(
    context: &Arc<dyn HostContext>,
    request: MindGetRequest,
) -> std::result::Result<MindState, ActionError> {
    storage::mind_view(context, &request.companion_id)
        .await
        .map_err(internal)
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
    let now = storage::now_iso8601();
    let mut stale = None;
    let written =
        storage::change::<MindRecord>(context, &storage::mind_key(&companion), |current| {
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
            "the mind of `{companion}` changed while it was written"
        )));
    }
    storage::mind_view(context, &companion)
        .await
        .map_err(internal)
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

/// The plugin's own data directory, when the host gave it one.
fn data_dir(context: &Arc<dyn HostContext>) -> std::result::Result<&Path, ActionError> {
    context.data_dir().ok_or_else(|| {
        ActionError::invalid_input("this host gave ene.memory no data directory to keep skills in")
    })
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

/// The head's memory tool, as the head sends it.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum MemoryCall {
    /// Keep one memory the person asked about.
    Remember {
        text: String,
        #[serde(default)]
        importance: Option<f64>,
        #[serde(default)]
        scope: Option<String>,
    },
    /// Look one topic up.
    Search {
        query: String,
        #[serde(default)]
        limit: Option<f64>,
    },
    /// Rewrite one premise memo on the spot.
    UpdatePremise {
        text: String,
        #[serde(default)]
        scope: Option<String>,
    },
    /// Change how much one memory matters.
    SetImportance { memory_id: String, importance: f64 },
}

impl MemoryCall {
    /// Whether the call asked for a memory the whole host shares.
    fn wants_shared(&self) -> bool {
        match self {
            Self::Remember { scope, .. } | Self::UpdatePremise { scope, .. } => {
                scope.as_deref() == Some("shared")
            }
            Self::Search { .. } | Self::SetImportance { .. } => false,
        }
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
    let Ok(action) = serde_json::from_value::<MemoryCall>(call.arguments) else {
        return Ok(error_output("この操作は、その形の引数では行えません。"));
    };
    let shared = action.wants_shared() && plugin.settings().shared_policy.shares();
    let wants_shared = action.wants_shared();
    Ok(match action {
        MemoryCall::Remember {
            text, importance, ..
        } => remember(&context, &companion, &text, importance, shared).await?,
        MemoryCall::Search { query, limit } => search(&context, &companion, &query, limit).await?,
        MemoryCall::UpdatePremise { text, .. } => {
            update_premise_tool(plugin, &context, &companion, &text, wants_shared).await?
        }
        MemoryCall::SetImportance {
            memory_id,
            importance,
        } => set_importance(&context, &companion, &memory_id, importance).await?,
    })
}

/// Stores one memory the companion was asked to keep.
async fn remember(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    text: &str,
    importance: Option<f64>,
    shared: bool,
) -> Result<ToolCallOutput> {
    let importance = importance
        .unwrap_or(storage::DEFAULT_IMPORTANCE)
        .clamp(0.0, storage::MAX_IMPORTANCE);
    let id = uuid::Uuid::now_v7().to_string();
    let metadata = MemoryMetadata::fresh(importance, Vec::new(), &storage::now_iso8601());
    let embedding = crate::recall::embed(context, text, EmbeddingPurpose::Document).await;
    let document = storage::memory_document(
        &id,
        (!shared).then(|| companion.clone()),
        &storage::clamp_chars(text, storage::MEMORY_TEXT_BUDGET),
        &metadata,
        embedding,
    )?;
    context.index_put(document).await?;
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
    query: &str,
    limit: Option<f64>,
) -> Result<ToolCallOutput> {
    let limit = limit.map_or(5, |value| value.clamp(1.0, 20.0) as usize);
    let embedding = crate::recall::embed(context, query, EmbeddingPurpose::Query).await;
    let hits = storage::search_memories(
        context,
        companion,
        Some(query.to_owned()),
        embedding,
        limit.saturating_mul(2),
    )
    .await?;
    if hits.is_empty() {
        return Ok(text_output("ぴったり合う思い出は見つかりませんでした。"));
    }
    let mut text = String::from("思い出したこと:\n");
    for hit in hits.iter().take(limit) {
        text.push_str(&format!("- {}\n", hit.text.trim()));
    }
    Ok(text_output(text))
}

/// Rewrites a premise memo on the spot, leaving the cached head alone.
async fn update_premise_tool(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    text: &str,
    wants_shared: bool,
) -> Result<ToolCallOutput> {
    // The shared memo is what the companions of this host live by, so the
    // person's `shared_policy` decides whether a companion may write it at all.
    if wants_shared && !plugin.settings().shared_policy.shares() {
        return Ok(error_output(
            "いまは仲間と共有しない設定なので、共通の前提メモは書き換えられません。",
        ));
    }
    let premise = if wants_shared {
        Premise::Shared
    } else {
        Premise::Companion(companion.clone())
    };
    let current = premise.load(context).await?;
    if !storage::fits(text, storage::PREMISE_BUDGET) {
        return Ok(overflow_output(
            "前提メモ",
            &current.text,
            storage::PREMISE_BUDGET,
            "action: update_premise の text に、全体を書き直した本文",
        ));
    }
    // The whole text over whatever the memo holds now: the companion read it
    // above, and the settings page's own revision check belongs to the screen.
    let request = MemoryUpdateRequest {
        id: premise.name(),
        text: Some(text.to_owned()),
        importance: None,
        base_revision: None,
    };
    match update_premise(plugin, context, &request, premise).await {
        Ok(_) => Ok(text_output(
            "前提メモを書き換えました。先頭のメモは次の会話圧縮で入れ替え、いまは今回の末尾で補います。",
        )),
        Err(_) => Ok(error_output(
            "前提メモはほかの書き込みと重なりました。少し置いて、もう一度書き直してください。",
        )),
    }
}

/// Changes how much one memory matters: only a memory the calling companion
/// owns, or a shared one, since another companion's private memory is not its
/// to weigh.
async fn set_importance(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    id: &str,
    importance: f64,
) -> Result<ToolCallOutput> {
    if !(0.0..=storage::MAX_IMPORTANCE).contains(&importance) {
        return Ok(error_output(format!(
            "大切さは 0 から {} までで指定します。",
            storage::MAX_IMPORTANCE
        )));
    }
    let Some(document) = context.index_get(id).await? else {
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
    context
        .index_put(IndexDocument {
            metadata: serde_json::to_value(&metadata)?,
            ..document
        })
        .await?;
    Ok(text_output(format!("大切さを {importance} に変えました。")))
}

/// The hands' `skill_manage` tool, as the hands send it.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum SkillCall {
    /// Write one learned skill, replacing what the name held.
    Create {
        name: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        context: Option<String>,
        #[serde(default)]
        body: String,
    },
    /// Rewrite part of one learned skill's body.
    Patch {
        name: String,
        old_text: String,
        new_text: String,
    },
    /// Delete one learned skill.
    Delete { name: String },
    /// Read one skill's body.
    Read { name: String },
}

/// The hands' `SKILL.md` tool: the companion's own learned procedures.
async fn skill_tool(plugin: &MemoryPlugin, call: PluginToolCall) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let Ok(dir) = data_dir(&context) else {
        return Ok(error_output(
            "このホストは作業用のデータ領域を渡していないため、スキルを残せません。",
        ));
    };
    let Ok(call) = serde_json::from_value::<SkillCall>(call.arguments) else {
        return Ok(error_output("この操作は、その形の引数では行えません。"));
    };
    match call {
        // `settings/skills/` belongs to the person: a companion that wrote the
        // same name there would only shadow their document.
        SkillCall::Create {
            name,
            description,
            context,
            body,
        } => {
            if skills::read_from(dir, Root::Settings, &name)?.is_some() {
                return Ok(error_output(
                    "このスキル名は利用者が設定で登録しているため変更できません。",
                ));
            }
            let request = SkillSaveRequest {
                name,
                description,
                context,
                body,
            };
            let document = skills::save(dir, Root::Conversation, &request)?;
            Ok(text_output(format!(
                "スキル `{}` を残しました。",
                document.name
            )))
        }
        SkillCall::Patch {
            name,
            old_text,
            new_text,
        } => {
            let Some(document) = skills::read_from(dir, Root::Conversation, &name)? else {
                return Ok(error_output(
                    if skills::read_from(dir, Root::Settings, &name)?.is_some() {
                        format!(
                            "スキル `{name}` は利用者が設定で登録しているため、ここからは直せません。設定画面から編集してください。"
                        )
                    } else {
                        format!("スキル `{name}` はまだありません。create で作ってください。")
                    },
                ));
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
        // The person's own document is deleted from the settings screen, never
        // by a companion.
        SkillCall::Delete { name } => {
            if skills::read_from(dir, Root::Conversation, &name)?.is_none() {
                return Ok(
                    if skills::read_from(dir, Root::Settings, &name)?.is_some() {
                        error_output(format!(
                            "スキル `{name}` は利用者が設定で登録しているため、設定画面から削除してください。"
                        ))
                    } else {
                        text_output(format!("スキル `{name}` はまだありません。"))
                    },
                );
            }
            skills::delete_from(dir, Root::Conversation, &name)?;
            Ok(text_output(format!("スキル `{name}` を消しました。")))
        }
        SkillCall::Read { name } => match skills::read(dir, &name)? {
            Some(document) => Ok(text_output(document.body)),
            None => Ok(error_output(format!("スキル `{name}` はまだありません。"))),
        },
    }
}

/// The hands' environment memo tool, as the hands send it.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ContextCall {
    /// Read one work context's memo.
    Get {
        #[serde(default)]
        scope: Option<String>,
    },
    /// Append to it.
    Add {
        #[serde(default)]
        scope: Option<String>,
        text: String,
    },
    /// Replace part of it.
    Replace {
        #[serde(default)]
        scope: Option<String>,
        old_text: String,
        new_text: String,
    },
    /// Remove part of it.
    Remove {
        #[serde(default)]
        scope: Option<String>,
        old_text: String,
    },
}

impl ContextCall {
    /// The work context the call names, when it names one.
    fn scope(&self) -> Option<&str> {
        match self {
            Self::Get { scope }
            | Self::Add { scope, .. }
            | Self::Replace { scope, .. }
            | Self::Remove { scope, .. } => scope.as_deref(),
        }
    }
}

/// The hands' environment memo tool: about 2,000 characters per work context,
/// never cut short.
async fn context_tool(plugin: &MemoryPlugin, call: PluginToolCall) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let Ok(call) = serde_json::from_value::<ContextCall>(call.arguments) else {
        return Ok(error_output("この操作は、その形の引数では行えません。"));
    };
    // One normal form for the scope, so the memo a session is shown is the memo
    // the hands wrote, whatever separators the two wrote it with.
    let scope = storage::normalize_scope(call.scope().unwrap_or_default());
    let record = storage::load_context_memory(&context, &scope).await?;
    let overflow = || {
        overflow_output(
            CONTEXT_LABEL,
            &record.text,
            storage::CONTEXT_BUDGET,
            CONTEXT_REWRITE,
        )
    };
    match call {
        ContextCall::Get { .. } => Ok(text_output(if record.text.trim().is_empty() {
            "まだ何も残っていません。".to_owned()
        } else {
            record.text
        })),
        ContextCall::Add { text, .. } => {
            let combined = if record.text.trim().is_empty() {
                text
            } else {
                format!("{}\n{text}", record.text.trim_end())
            };
            if !storage::fits(&combined, storage::CONTEXT_BUDGET) {
                return Ok(overflow());
            }
            save_context(&context, &scope, &record.text, &combined).await
        }
        ContextCall::Replace {
            old_text, new_text, ..
        } => {
            if !record.text.contains(&old_text) {
                return Ok(error_output("その文は環境メモに見つかりませんでした。"));
            }
            let updated = record.text.replace(&old_text, &new_text);
            if !storage::fits(&updated, storage::CONTEXT_BUDGET) {
                return Ok(overflow());
            }
            save_context(&context, &scope, &record.text, &updated).await
        }
        ContextCall::Remove { old_text, .. } => {
            if !record.text.contains(&old_text) {
                return Ok(error_output("その文は環境メモに見つかりませんでした。"));
            }
            let updated = record.text.replace(&old_text, "");
            save_context(&context, &scope, &record.text, &updated).await
        }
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
            "{CONTEXT_LABEL}（{scope}）はほかの書き込みと重なりました。読み直して、もう一度どうぞ。"
        )));
    }
    Ok(text_output(format!(
        "{CONTEXT_LABEL}（{scope}）を更新しました。"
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
