//! The background compaction: memories, `Mind` and the premise memos in
//! parallel with the core summary, and Slow Reflection now and then.
//!
//! The host fires this hook over the message range it is about to compress, at
//! the same time as it builds the summary, so nobody waits for it. It is
//! idempotent: the watermark it keeps names the last message range it settled,
//! and firing again for the same range does nothing at all.
//!
//! Three rules keep the person in charge of their own data:
//!
//! - An edit they made while the model was thinking wins. The revisions of
//!   `Mind` and of both premise memos are read before the call and checked again
//!   before writing, and a bumped one is left exactly as the person left it.
//! - A superseded memory is lowered to importance 2 instead of being deleted, so
//!   history stays and the correction outranks it.
//! - `last_accessed_at` only moves for a memory that was both injected into this
//!   companion's last turn *and* reported as used. Being a search candidate does
//!   not count as use.
//!
//! A fourth rule covers erasure: a history erase or a companion deletion that
//! lands while the model is thinking invalidates everything the reflection was
//! built on. The guard below is re-read at every write group, and the whole
//! reflection is dropped — memories, `Mind`, premises, `Growth`, the watermark
//! and the cached head — rather than resurrecting records the person erased.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use anyhow::Result;
use ene_domain::id::{CompanionId, MessageId};
use ene_domain::types::{EmbeddingPurpose, ModelPriority};
use ene_plugin_abi::actions::MindState;
use ene_plugin_abi::hooks::OnCompactInput;
use ene_plugin_abi::host::{HostContext, IndexDocument};
use ene_plugin_abi::model::{EmbeddingRequest, LanguageRequest, Message, ToolChoice};
use serde_json::Value;

use crate::recall;
use crate::storage::{self, GrowthItem, GrowthRecord, MemoryMetadata, PremiseRecord};
use crate::{EMBEDDING_SLOT, MemoryPlugin, REFLECTION_SLOT, SharedPolicy};

/// How many characters of the raw log the reflection is shown.
const TRANSCRIPT_BUDGET: usize = 6_000;
/// How many memories Slow Reflection distils tendencies from.
const DISTILLED_MEMORIES: usize = 20;

/// What the model is told to answer with: JSON, and only JSON.
const REFLECTION_PROMPT: &str = "あなたはコンパニオンの長期記憶を整理する係です。会話の断片から、\
これからも覚えておく価値のあることだけを抜き出します。出力は次の形の JSON だけにし、\
前後に説明もコードブロックも付けません。\n\
{\"memories\":[{\"text\":\"覚えておく一文\",\"importance\":2,\"scope\":\"companion\",\
\"source_message_ids\":[\"根拠の発言 id\"]}],\"supersedes\":[{\"id\":\"置き換える記憶の id\"}],\
\"mind\":{\"emotion\":\"いまの感情\",\"relationship\":\"関係\",\"tendency\":\"傾向\",\"interest\":\"関心\"},\
\"premise_shared\":\"利用者について常に押さえる客観的な前提（無ければ null）\",\
\"premise_companion\":\"この子との呼び方や話し方の前提（無ければ null）\",\
\"used_memory_ids\":[\"実際に発話で使った記憶の id\"]}\n\
importance は 0（忘れてよい）から 9（とても大事）までです。\
supersedes には、直前の記憶と食い違う新しい事実を書いたときだけ、古い記憶の id を入れます。\
used_memory_ids には、下に並べた記憶のうち、実際に会話で触れたものだけを入れてください。";

/// What the model is told when Slow Reflection runs: repeated tendencies only.
const GROWTH_PROMPT: &str = "あなたはコンパニオンの長期熟成を担当します。これまでの傾向と最近の思い出から、\
繰り返し現れたいくつかの傾向だけを選び、次の形の JSON だけを返します。\
前後に説明もコードブロックも付けません。\n\
{\"growth\":[\"これまでの傾向を一文で\"]}\n\
傾向は命令や規則ではなく、観察された様子として書きます。思い出から読み取れないことは書かず、\
同じ内容を重ねません。多くても 20 件です。";

/// Runs the parallel compaction for one message range.
pub(crate) async fn on_compact(plugin: &MemoryPlugin, input: OnCompactInput) -> Result<()> {
    let context = plugin.context()?;
    let guard = EraseGuard::capture(plugin, &context);
    let companion = input.companion_id.clone();
    let mut compact = storage::load_compact(&context, &companion).await?;
    if compact.last_end_message_id.as_deref() == Some(input.end_message_id.as_str()) {
        return Ok(());
    }
    let snapshot = Snapshot::read(plugin, &context, &companion).await?;
    let settings = plugin.settings();
    if let Some(reflection) = reflect(&context, &input, &snapshot, settings.shared_policy).await {
        // Anything erased while the model was thinking makes the whole
        // reflection stale: discard it instead of writing the erased records
        // back.
        if guard.discarded(&companion) {
            return Ok(());
        }
        // A part of the reflection that cannot be written is logged, not thrown:
        // the conversation carries on and the watermark still moves past it.
        if let Err(error) = apply(
            &guard,
            &context,
            &companion,
            settings.shared_policy,
            &snapshot,
            &reflection,
        )
        .await
        {
            tracing::warn!(%error, "ene.memory kept only part of the reflection");
        }
        if guard.discarded(&companion) {
            return Ok(());
        }
        // Everything this range's reflection was shown has now been settled, so
        // the ids are no longer eligible for `used_memory_ids`.
        plugin.update_companion(&companion, |state| state.clear_injected(&snapshot.injected));
    }
    compact.compaction_count = compact.compaction_count.saturating_add(1);
    if settings.slow_reflection_interval > 0
        && compact.compaction_count % settings.slow_reflection_interval == 0
        && slow_reflection(&guard, &context, &companion, &snapshot).await
    {
        compact.last_reflection_at = Some(storage::now_iso8601());
    }
    if guard.discarded(&companion) {
        return Ok(());
    }
    compact.last_end_message_id = Some(input.end_message_id.as_str().to_owned());
    storage::save_compact(&context, &companion, &compact).await?;
    if guard.discarded(&companion) {
        return Ok(());
    }
    recall::refresh_after_compaction(plugin, &context, &companion).await
}

/// The erase epoch a compaction started under, so a history erase or a companion
/// deletion that lands while the model is thinking cannot be undone by the
/// writes that follow.
#[derive(Clone, Copy)]
struct EraseGuard<'a> {
    plugin: &'a MemoryPlugin,
    context: &'a Arc<dyn HostContext>,
    /// The host's counter when the compaction started.
    host_generation: u64,
    /// This plugin's own counter when the compaction started.
    local_epoch: u64,
}

impl fmt::Debug for EraseGuard<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EraseGuard")
            .field("host_generation", &self.host_generation)
            .field("local_epoch", &self.local_epoch)
            .finish()
    }
}

impl<'a> EraseGuard<'a> {
    /// Reads both counters before anything is read from the store.
    fn capture(plugin: &'a MemoryPlugin, context: &'a Arc<dyn HostContext>) -> Self {
        Self {
            plugin,
            context,
            host_generation: context.erase_generation(),
            local_epoch: plugin.erase_epoch(),
        }
    }

    /// Whether an erase happened since the capture, logged once per checkpoint.
    fn discarded(&self, companion: &CompanionId) -> bool {
        if !is_erased(
            self.plugin,
            self.context,
            self.host_generation,
            self.local_epoch,
        ) {
            return false;
        }
        tracing::debug!(
            %companion,
            "ene.memory discards a reflection of records the person erased"
        );
        true
    }
}

/// Whether either erase counter moved since a compaction captured it.
fn is_erased(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    host_generation: u64,
    local_epoch: u64,
) -> bool {
    context.erase_generation() != host_generation || plugin.erase_epoch() != local_epoch
}

/// What the store held when the reflection started, so a later write can tell
/// whether the person edited the same record in the meantime.
#[derive(Clone, Debug)]
struct Snapshot {
    premise_shared: PremiseRecord,
    premise_companion: PremiseRecord,
    growth: GrowthRecord,
    mind: Option<MindState>,
    injected: BTreeSet<String>,
}

impl Snapshot {
    /// Reads the records a reflection may rewrite.
    async fn read(
        plugin: &MemoryPlugin,
        context: &Arc<dyn HostContext>,
        companion: &CompanionId,
    ) -> Result<Self> {
        Ok(Self {
            premise_shared: storage::load_shared_premise(context).await?,
            premise_companion: storage::load_companion_premise(context, companion).await?,
            growth: storage::load_growth(context, companion).await?,
            mind: storage::load_mind(context, companion).await?,
            injected: storage::injected_ids(plugin, companion),
        })
    }

    /// The revision the `Mind` had, or `0` when it had none.
    fn mind_revision(&self) -> u64 {
        self.mind.as_ref().map_or(0, |mind| mind.revision)
    }
}

/// One memory the reflection extracted, before it is stored.
#[derive(Clone, Debug, Default, PartialEq)]
struct ExtractedMemory {
    text: String,
    importance: Option<f64>,
    scope: Option<String>,
    source_message_ids: Vec<MessageId>,
}

/// The four facets of `Mind` a reflection may rewrite.
#[derive(Clone, Debug, Default, PartialEq)]
struct MindPatch {
    emotion: Option<String>,
    relationship: Option<String>,
    tendency: Option<String>,
    interest: Option<String>,
}

/// Everything one reflection answered, tolerantly read.
#[derive(Clone, Debug, Default, PartialEq)]
struct Reflection {
    memories: Vec<ExtractedMemory>,
    supersedes: Vec<String>,
    mind: Option<MindPatch>,
    premise_shared: Option<String>,
    premise_companion: Option<String>,
    used_memory_ids: Vec<String>,
}

/// Asks the reflection model what to remember, never failing the compaction.
async fn reflect(
    context: &Arc<dyn HostContext>,
    input: &OnCompactInput,
    snapshot: &Snapshot,
    policy: SharedPolicy,
) -> Option<Reflection> {
    let request = reflection_request(input, snapshot, policy);
    let response = match context.model_language(request, None).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, "ene.memory keeps the turn without a reflection");
            return None;
        }
    };
    parse_reflection(&response.text())
}

/// The reflection call: the whole range, the records it may rewrite, and the
/// memories this companion was last shown.
fn reflection_request(
    input: &OnCompactInput,
    snapshot: &Snapshot,
    policy: SharedPolicy,
) -> LanguageRequest {
    LanguageRequest {
        companion_id: None,
        model: REFLECTION_SLOT.to_owned(),
        messages: vec![
            Message::system(REFLECTION_PROMPT.to_owned()),
            Message::user(reflection_prompt(input, snapshot, policy)),
        ],
        tools: Vec::new(),
        tool_choice: ToolChoice::None,
        output_schema: None,
        reasoning: None,
        max_tokens: Some(1_500),
        temperature: Some(0.2),
        priority: ModelPriority::Background,
        local_only: false,
        cache_prefix_end: None,
    }
}

/// The user half of the reflection call.
fn reflection_prompt(input: &OnCompactInput, snapshot: &Snapshot, policy: SharedPolicy) -> String {
    let mut prompt = String::from("## 共有の基準\n");
    prompt.push_str(shared_policy_note(policy));
    prompt.push('\n');
    prompt.push_str(&memo_section(
        "いまの前提メモ（共通）",
        &snapshot.premise_shared.text,
    ));
    prompt.push_str(&memo_section(
        "いまの前提メモ（この子）",
        &snapshot.premise_companion.text,
    ));
    prompt.push_str(&mind_section(snapshot.mind.as_ref()));
    prompt.push_str(&growth_section(&snapshot.growth));
    prompt.push_str("## 直前のターンで見せた記憶の id\n");
    for id in &snapshot.injected {
        prompt.push_str("- ");
        prompt.push_str(id);
        prompt.push('\n');
    }
    prompt.push_str("## 会話\n");
    prompt.push_str(&transcript(input));
    prompt
}

/// What the sharing policy means for the memories of this range.
fn shared_policy_note(policy: SharedPolicy) -> &'static str {
    match policy {
        SharedPolicy::None => "共有しない設定です。scope は必ず companion にしてください。",
        SharedPolicy::ObjectiveFacts => {
            "scope を shared にしてよいのは、近況や客観的な事実だけです。個人的な思い出は companion にします。"
        }
        SharedPolicy::Broad => {
            "仲間と分け合ってよさそうなことは、scope を shared にして広めに共有してかまいません。"
        }
    }
}

/// One titled block of a memo or facet, when it holds anything.
fn memo_section(title: &str, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    format!("## {title}\n{text}\n")
}

/// The `Mind` the reflection is refining.
fn mind_section(mind: Option<&MindState>) -> String {
    let Some(mind) = mind else {
        return String::new();
    };
    let mut section = String::from("## いまの心\n");
    for (label, facet) in [
        ("感情", &mind.emotion),
        ("関係", &mind.relationship),
        ("傾向", &mind.tendency),
        ("関心", &mind.interest),
    ] {
        if !facet.trim().is_empty() {
            section.push_str("- ");
            section.push_str(label);
            section.push_str(": ");
            section.push_str(facet.trim());
            section.push('\n');
        }
    }
    section
}

/// The tendencies `Growth` has noticed so far.
fn growth_section(growth: &GrowthRecord) -> String {
    if growth.items.is_empty() {
        return String::new();
    }
    let mut section = String::from("## これまでの傾向\n");
    for item in &growth.items {
        section.push_str("- ");
        section.push_str(item.text.trim());
        section.push('\n');
    }
    section
}

/// The raw log of the range, newest part kept when it is long.
fn transcript(input: &OnCompactInput) -> String {
    let joined = input
        .messages
        .iter()
        .map(|message| format!("[{}]: {}", message.speaker_name, message.text))
        .collect::<Vec<_>>()
        .join("\n");
    tail_chars(&joined, TRANSCRIPT_BUDGET)
}

/// The last `budget` characters of `text`.
fn tail_chars(text: &str, budget: usize) -> String {
    let total = text.chars().count();
    if total <= budget {
        return text.to_owned();
    }
    text.chars().skip(total - budget).collect()
}

/// The reflection a model answered, however much of it it filled in.
fn parse_reflection(text: &str) -> Option<Reflection> {
    let value: Value = serde_json::from_str(json_body(text)?).ok()?;
    Some(Reflection {
        memories: array_of(&value, "memories")
            .iter()
            .filter_map(extracted_memory)
            .collect(),
        supersedes: identifier_list(&value, "supersedes"),
        mind: value.get("mind").map(mind_patch),
        premise_shared: text_of(&value, "premise_shared"),
        premise_companion: text_of(&value, "premise_companion"),
        used_memory_ids: identifier_list(&value, "used_memory_ids"),
    })
}

/// The JSON object of an answer, however the model wrapped it.
fn json_body(text: &str) -> Option<&str> {
    let cleaned = strip_code_fences(text);
    let start = cleaned.find(['{', '['])?;
    let end = cleaned.rfind(['}', ']'])?;
    (end > start).then(|| &cleaned[start..=end])
}

/// An answer with its markdown fences taken off.
fn strip_code_fences(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let rest = rest.split_once('\n').map_or(rest, |(_, body)| body);
    rest.rsplit_once("```")
        .map_or(rest, |(body, _)| body)
        .trim()
}

/// One array field of a reflection answer.
fn array_of<'a>(value: &'a Value, field: &str) -> &'a [Value] {
    value
        .get(field)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The string ids of one array field.
fn identifier_list(value: &Value, field: &str) -> Vec<String> {
    array_of(value, field)
        .iter()
        .filter_map(identifier)
        .collect()
}

/// One id, given bare or as the `id` of an object.
fn identifier(value: &Value) -> Option<String> {
    value
        .as_str()
        .or_else(|| value.get("id").and_then(Value::as_str))
        .or_else(|| value.get("memory_id").and_then(Value::as_str))
        .map(str::to_owned)
}

/// One string field of a reflection answer.
fn text_of(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(str::to_owned)
}

/// One extracted memory, given bare or as an object.
fn extracted_memory(value: &Value) -> Option<ExtractedMemory> {
    if let Some(text) = value.as_str() {
        return Some(ExtractedMemory {
            text: text.to_owned(),
            ..ExtractedMemory::default()
        });
    }
    let text = value.get("text").and_then(Value::as_str)?.to_owned();
    Some(ExtractedMemory {
        text,
        importance: value.get("importance").and_then(Value::as_f64),
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .map(str::to_owned),
        source_message_ids: array_of(value, "source_message_ids")
            .iter()
            .filter_map(Value::as_str)
            .map(MessageId::from)
            .collect(),
    })
}

/// The `Mind` facets an answer names.
fn mind_patch(value: &Value) -> MindPatch {
    MindPatch {
        emotion: text_of(value, "emotion"),
        relationship: text_of(value, "relationship"),
        tendency: text_of(value, "tendency"),
        interest: text_of(value, "interest"),
    }
}

/// Writes everything one reflection answered, each record only where the
/// person has not edited it since, and nothing at all once they erased it.
async fn apply(
    guard: &EraseGuard<'_>,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    policy: SharedPolicy,
    snapshot: &Snapshot,
    reflection: &Reflection,
) -> Result<()> {
    store_memories(guard, context, companion, policy, &reflection.memories).await?;
    supersede_memories(context, &reflection.supersedes).await?;
    confirm_usage(context, &snapshot.injected, &reflection.used_memory_ids).await?;
    if guard.discarded(companion) {
        return Ok(());
    }
    update_mind(
        guard,
        context,
        companion,
        snapshot.mind_revision(),
        reflection.mind.as_ref(),
    )
    .await?;
    if guard.discarded(companion) {
        return Ok(());
    }
    update_premise(guard, context, companion, snapshot, reflection).await
}

/// Stores the memories the reflection extracted, embedded when a model answers.
async fn store_memories(
    guard: &EraseGuard<'_>,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    policy: SharedPolicy,
    memories: &[ExtractedMemory],
) -> Result<()> {
    let kept: Vec<&ExtractedMemory> = memories
        .iter()
        .filter(|memory| !memory.text.trim().is_empty())
        .collect();
    if kept.is_empty() {
        return Ok(());
    }
    let texts: Vec<String> = kept
        .iter()
        .map(|memory| memory.text.trim().to_owned())
        .collect();
    let embeddings = document_embeddings(context, &texts).await;
    if guard.discarded(companion) {
        return Ok(());
    }
    let now = storage::now_iso8601();
    for (index, memory) in kept.iter().enumerate() {
        let shared = memory.scope.as_deref() == Some("shared") && policy.shares();
        let importance = memory
            .importance
            .unwrap_or(storage::DEFAULT_IMPORTANCE)
            .clamp(0.0, storage::MAX_IMPORTANCE);
        let metadata = MemoryMetadata::fresh(importance, memory.source_message_ids.clone(), &now);
        let owner = if shared {
            None
        } else {
            Some(companion.clone())
        };
        let document = storage::memory_document(
            &uuid::Uuid::now_v7().to_string(),
            owner,
            &storage::clamp_chars(&texts[index], storage::MEMORY_TEXT_BUDGET),
            &metadata,
            embeddings.get(index).cloned().flatten(),
        )?;
        if let Err(error) = storage::put_memory(context, document).await {
            tracing::warn!(%error, "ene.memory could not store a memory");
        }
    }
    Ok(())
}

/// The embeddings of the extracted memories, when an embedding model answers.
async fn document_embeddings(
    context: &Arc<dyn HostContext>,
    texts: &[String],
) -> Vec<Option<(Vec<f32>, String)>> {
    let request = EmbeddingRequest {
        model: EMBEDDING_SLOT.to_owned(),
        input: texts.to_vec(),
        purpose: EmbeddingPurpose::Document,
        priority: ModelPriority::Background,
        local_only: false,
    };
    match context.model_embedding(request).await {
        Ok(response) => {
            let space = response.space_id;
            response
                .vectors
                .into_iter()
                .map(|vector| Some((vector, space.clone())))
                .collect()
        }
        Err(error) => {
            tracing::debug!(%error, "ene.memory stores memories without embeddings");
            vec![None; texts.len()]
        }
    }
}

/// Lowers the memories a reflection replaced to importance 2, keeping history.
async fn supersede_memories(context: &Arc<dyn HostContext>, supersedes: &[String]) -> Result<()> {
    let now = storage::now_iso8601();
    for id in supersedes {
        let Some(document) = storage::get_memory(context, id).await? else {
            continue;
        };
        let mut metadata = storage::metadata_of(&document.metadata);
        metadata.importance = metadata.importance.min(storage::SUPERSEDED_IMPORTANCE);
        metadata.updated_at = now.clone();
        metadata.revision = metadata.revision.saturating_add(1);
        let updated = IndexDocument {
            metadata: serde_json::to_value(&metadata)?,
            ..document
        };
        if let Err(error) = storage::put_memory(context, updated).await {
            tracing::warn!(%error, "ene.memory could not lower a superseded memory");
        }
    }
    Ok(())
}

/// Moves `last_accessed_at` only for memories both injected and confirmed used.
async fn confirm_usage(
    context: &Arc<dyn HostContext>,
    injected: &BTreeSet<String>,
    used: &[String],
) -> Result<()> {
    let now = storage::now_iso8601();
    let mut touched = BTreeSet::new();
    for id in used {
        if !injected.contains(id) || !touched.insert(id.clone()) {
            continue;
        }
        let Some(document) = storage::get_memory(context, id).await? else {
            continue;
        };
        let mut metadata = storage::metadata_of(&document.metadata);
        metadata.last_accessed_at = now.clone();
        metadata.revision = metadata.revision.saturating_add(1);
        let updated = IndexDocument {
            metadata: serde_json::to_value(&metadata)?,
            ..document
        };
        if let Err(error) = storage::put_memory(context, updated).await {
            tracing::warn!(%error, "ene.memory could not record a used memory");
        }
    }
    Ok(())
}

/// Writes the `Mind` the reflection refined, unless the person edited it first.
async fn update_mind(
    guard: &EraseGuard<'_>,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    expected_revision: u64,
    patch: Option<&MindPatch>,
) -> Result<()> {
    let Some(patch) = patch else {
        return Ok(());
    };
    let current = storage::load_mind(context, companion)
        .await?
        .unwrap_or_else(|| storage::empty_mind(companion));
    if guard.discarded(companion) {
        return Ok(());
    }
    if current.revision != expected_revision {
        tracing::debug!(
            companion = %companion,
            "ene.memory keeps the mind the person edited"
        );
        return Ok(());
    }
    let updated = MindState {
        companion_id: companion.clone(),
        emotion: pick(&patch.emotion, &current.emotion),
        relationship: pick(&patch.relationship, &current.relationship),
        tendency: pick(&patch.tendency, &current.tendency),
        interest: pick(&patch.interest, &current.interest),
        revision: current.revision.saturating_add(1),
        updated_at: storage::now_iso8601(),
    };
    storage::save_mind(context, companion, &updated).await
}

/// One facet an answer named, or the one already there.
fn pick(patch: &Option<String>, current: &str) -> String {
    match patch {
        Some(text) if !text.trim().is_empty() => text.trim().to_owned(),
        _ => current.to_owned(),
    }
}

/// Writes the two premise memos the reflection rewrote.
async fn update_premise(
    guard: &EraseGuard<'_>,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    snapshot: &Snapshot,
    reflection: &Reflection,
) -> Result<()> {
    write_premise(
        guard,
        context,
        companion,
        storage::PREMISE_SHARED_KEY,
        reflection.premise_shared.as_deref(),
        snapshot.premise_shared.revision,
    )
    .await?;
    let key = storage::premise_companion_key(companion);
    write_premise(
        guard,
        context,
        companion,
        &key,
        reflection.premise_companion.as_deref(),
        snapshot.premise_companion.revision,
    )
    .await
}

/// Writes one premise memo, unless the person edited it while the model thought.
async fn write_premise(
    guard: &EraseGuard<'_>,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    key: &str,
    text: Option<&str>,
    expected_revision: u64,
) -> Result<()> {
    let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(());
    };
    let current = storage::load_premise(context, key).await?;
    if guard.discarded(companion) {
        return Ok(());
    }
    if current.revision != expected_revision {
        tracing::debug!(key, "ene.memory keeps the premise the person edited");
        return Ok(());
    }
    let record = PremiseRecord {
        text: storage::clamp_chars(text, storage::PREMISE_BUDGET),
        updated_at: storage::now_iso8601(),
        revision: current.revision.saturating_add(1),
    };
    storage::save_premise(context, key, &record).await
}

/// Distils the tendencies repeated across recent memories into `Growth`.
async fn slow_reflection(
    guard: &EraseGuard<'_>,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    snapshot: &Snapshot,
) -> bool {
    let memories = storage::list_memories(context, Some(companion), None, DISTILLED_MEMORIES)
        .await
        .unwrap_or_default();
    let request = growth_request(snapshot, &memories);
    let response = match context.model_language(request, None).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, "ene.memory keeps the growth it has");
            return false;
        }
    };
    let Some(tendencies) = parse_growth(&response.text()) else {
        return false;
    };
    // The growth the reflection refined may have been erased while the model
    // thought: writing it back would resurrect it.
    if guard.discarded(companion) {
        return false;
    }
    let Ok(current) = storage::load_growth(context, companion).await else {
        return false;
    };
    if current.revision != snapshot.growth.revision {
        tracing::debug!(
            companion = %companion,
            "ene.memory keeps the growth the person edited"
        );
        return false;
    }
    let record = merged_growth(&current, &tendencies, &storage::now_iso8601());
    storage::save_growth(context, companion, &record)
        .await
        .is_ok()
}

/// The Slow Reflection call over the tendencies and the recent memories.
fn growth_request(
    snapshot: &Snapshot,
    memories: &[ene_plugin_abi::host::IndexHit],
) -> LanguageRequest {
    let mut prompt = growth_section(&snapshot.growth);
    prompt.push_str("## 最近の思い出\n");
    for memory in memories {
        prompt.push_str("- ");
        prompt.push_str(memory.text.trim());
        prompt.push('\n');
    }
    LanguageRequest {
        companion_id: None,
        model: REFLECTION_SLOT.to_owned(),
        messages: vec![
            Message::system(GROWTH_PROMPT.to_owned()),
            Message::user(prompt),
        ],
        tools: Vec::new(),
        tool_choice: ToolChoice::None,
        output_schema: None,
        reasoning: None,
        max_tokens: Some(800),
        temperature: Some(0.2),
        priority: ModelPriority::Background,
        local_only: false,
        cache_prefix_end: None,
    }
}

/// The tendencies a Slow Reflection answered.
fn parse_growth(text: &str) -> Option<Vec<String>> {
    let value: Value = serde_json::from_str(json_body(text)?).ok()?;
    let items = match &value {
        Value::Array(items) => items.as_slice(),
        other => array_of(other, "growth"),
    };
    let tendencies: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    (!tendencies.is_empty()).then_some(tendencies)
}

/// The `Growth` a reflection rewrote, keeping the id of every tendency it kept.
fn merged_growth(current: &GrowthRecord, tendencies: &[String], now: &str) -> GrowthRecord {
    let mut items: Vec<GrowthItem> = Vec::new();
    for text in tendencies {
        let id = current
            .items
            .iter()
            .find(|item| &item.text == text)
            .map_or_else(|| uuid::Uuid::now_v7().to_string(), |item| item.id.clone());
        items.push(GrowthItem {
            id,
            text: text.clone(),
            updated_at: now.to_owned(),
        });
    }
    items.truncate(storage::MAX_GROWTH_ITEMS);
    GrowthRecord {
        items,
        updated_at: now.to_owned(),
        revision: current.revision.saturating_add(1),
    }
}
