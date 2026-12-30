//! What one turn's prompt is shown: the cached head, and the per-turn tail.
//!
//! The head (the [`PromptContribution::static_prefix`]) holds `Growth` and the
//! two premise memos and is rewritten only when a compaction settles the
//! conversation, so the provider's KV cache of layers 1 and 2 keeps hitting. A
//! premise edited mid-conversation therefore never touches the cached head: the
//! new text rides in the tail until the next compaction rebuilds the head.
//!
//! The tail (the [`PromptContribution::dynamic_tail`]) holds the pending premise
//! edit, `Mind` — with an emotion that has faded left out six hours after it was
//! written — and the episodic memories this turn's own words bring back.
//! Injecting a memory does not count as using it: only the reflection's word
//! does, so `last_accessed_at` stays where it was.
//!
//! A work session is built from the tail alone: the hands see the environment
//! memos of the scopes the session acts on and the summaries of the skills that
//! belong to it, never the companion's `Growth`, premise, `Mind` or memories.

use std::sync::Arc;

use anyhow::Result;
use ene_domain::id::CompanionId;
use ene_domain::types::{EmbeddingPurpose, ModelPriority};
use ene_plugin_abi::actions::MindState;
use ene_plugin_abi::hooks::{BeforeTurnInput, PromptContribution};
use ene_plugin_abi::host::{HostContext, IndexHit};
use ene_plugin_abi::model::{EmbeddingRequest, EmbeddingResponse};

use crate::storage::{self, GrowthRecord};
use crate::{EMBEDDING_SLOT, MemoryPlugin};

/// How long the query embedding may take before recall falls back to the text
/// side of the index: the person is waiting for an answer, not for a vector.
const EMBEDDING_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(800);
/// How long an unrecalled memory takes to look half as recent, in hours.
const RECENCY_HOURS: f64 = 72.0;
/// How many more candidates than recalled memories the index is asked for.
const CANDIDATE_SLACK: usize = 4;

/// Builds one turn's contribution: the cached head and the per-turn tail.
pub(crate) async fn before_turn(
    plugin: &MemoryPlugin,
    input: BeforeTurnInput,
) -> Result<PromptContribution> {
    if input.is_work_session {
        return hands(plugin, &input).await;
    }
    head(plugin, &input).await
}

/// The dialogue head: `Growth` and the premise memos in front, this turn's
/// context behind.
async fn head(plugin: &MemoryPlugin, input: &BeforeTurnInput) -> Result<PromptContribution> {
    let context = plugin.context()?;
    let companion = input.companion_id.clone();
    let static_prefix = static_prefix(plugin, &context, &companion).await?;
    let mut tail = String::new();
    let pending = plugin.companion_state(&companion).pending_deltas();
    if !pending.is_empty() {
        tail.push_str("## 前提メモの訂正（いまから反映）\n");
        for delta in pending {
            tail.push_str(&delta);
        }
    }
    if let Some(mind) = storage::load_mind_view(&context, &companion).await? {
        tail.push_str(&render_mind(&mind));
    }
    // A turn woken by a schedule, an observation or a work run has no person's
    // words to go by, so what woke it is the handiest cue.
    let cue = [input.user_text.as_deref(), input.stimulus_text.as_deref()]
        .into_iter()
        .flatten()
        .find(|text| !text.trim().is_empty());
    if let Some(cue) = cue {
        let recalled =
            recall_memories(&context, &companion, cue, plugin.settings().recall_limit).await;
        if !recalled.is_empty() {
            tail.push_str("## 思い出したこと\n");
            for memory in &recalled {
                tail.push_str("- ");
                tail.push_str(&memory.text);
                tail.push('\n');
            }
            // The ids accumulate across turns: a compaction settles everything a
            // range was shown, not only what its last turn happened to recall.
            plugin.update_companion(&companion, |state| {
                state.add_injected(recalled.into_iter().map(|memory| memory.id));
            });
        }
    }
    Ok(PromptContribution {
        static_prefix,
        dynamic_tail: non_empty(tail),
    })
}

/// The hands: the environment memos of this session's scopes and the skill
/// summaries, and nothing of the companion's own mind.
async fn hands(plugin: &MemoryPlugin, input: &BeforeTurnInput) -> Result<PromptContribution> {
    let context = plugin.context()?;
    let mut tail = String::new();
    for (scope, memo) in storage::context_memories(&context, &input.context_scopes).await? {
        tail.push_str("## 作業先の環境メモ（");
        tail.push_str(&scope);
        tail.push_str("）\n");
        tail.push_str(memo.trim_end());
        tail.push('\n');
    }
    let skills = crate::skills::summaries_for(&context, &input.context_scopes)?;
    if !skills.is_empty() {
        tail.push_str("## 使えるスキル（必要なら本文を読む）\n");
        for skill in skills {
            tail.push_str("- ");
            tail.push_str(&skill.name);
            tail.push_str(": ");
            tail.push_str(&skill.description);
            tail.push('\n');
        }
    }
    Ok(PromptContribution {
        static_prefix: None,
        dynamic_tail: non_empty(tail),
    })
}

/// The cached head, read from the store only the first time after a compaction,
/// an erase or a restart.
async fn static_prefix(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<Option<String>> {
    if let Some(cached) = plugin.companion_state(companion).prefix() {
        return Ok(cached);
    }
    let prefix = build_static_prefix(context, companion).await?;
    plugin.update_companion(companion, |state| {
        state.store_prefix(prefix.clone());
    });
    Ok(prefix)
}

/// Reads `Growth` and the two premise memos as the head the prompt shows.
async fn build_static_prefix(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<Option<String>> {
    let growth = storage::load_growth(context, companion).await?;
    let shared = storage::load_shared_premise(context).await?;
    let own = storage::load_companion_premise(context, companion).await?;
    let mut head = String::new();
    head.push_str(&render_growth(&growth));
    for (title, memo) in [("## 利用者の前提", &shared), ("## この子との前提", &own)] {
        let text = memo.text.trim();
        if !text.is_empty() {
            head.push_str(title);
            head.push('\n');
            head.push_str(text);
            head.push('\n');
        }
    }
    Ok(non_empty(head))
}

/// `Growth` as tendencies noticed so far, never as rules to follow.
pub(crate) fn render_growth(growth: &GrowthRecord) -> String {
    if growth.items.is_empty() {
        return String::new();
    }
    let mut head = String::from("## これまでの傾向\n");
    for item in &growth.items {
        head.push_str("- ");
        head.push_str(item.text.trim());
        head.push('\n');
    }
    head
}

/// Rebuilds the cached head after a compaction and drops both carried premise
/// edits, which the rebuilt head now holds.
pub(crate) async fn refresh_after_compaction(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
) -> Result<()> {
    let prefix = build_static_prefix(context, companion).await?;
    plugin.update_companion(companion, |state| {
        state.store_prefix(prefix.clone());
        state.clear_pending_deltas();
    });
    Ok(())
}

/// `Mind` as the prompt shows it: only the facets that hold anything, and an
/// emotion only while it has not faded. Nothing is invented for a facet that
/// decayed — the companion simply reads as its own self again.
pub(crate) fn render_mind(state: &MindState) -> String {
    let mut tail = String::new();
    for (label, facet) in [
        ("感情", &state.emotion),
        ("関係", &state.relationship),
        ("傾向", &state.tendency),
        ("関心", &state.interest),
    ] {
        let text = facet.trim();
        if !text.is_empty() {
            if tail.is_empty() {
                tail.push_str("## いまの心\n");
            }
            tail.push_str("- ");
            tail.push_str(label);
            tail.push_str(": ");
            tail.push_str(text);
            tail.push('\n');
        }
    }
    tail
}

/// One memory brought back by this turn's own words.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Recalled {
    pub(crate) id: String,
    pub(crate) text: String,
}

/// The memories this turn's words bring back, most human-weighted first.
async fn recall_memories(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    cue: &str,
    limit: usize,
) -> Vec<Recalled> {
    let query = cue.trim();
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let embedding = query_embedding(context, query).await;
    let hits = match storage::search_memories(
        context,
        companion,
        Some(query.to_owned()),
        embedding,
        limit.saturating_mul(CANDIDATE_SLACK),
    )
    .await
    {
        Ok(hits) => hits,
        Err(error) => {
            tracing::debug!(%error, "ene.memory recalls without its index");
            return Vec::new();
        }
    };
    let mut scored: Vec<(f64, Recalled)> = hits
        .into_iter()
        .filter_map(|hit| scored_hit(&hit))
        .collect();
    scored.sort_by(|left, right| right.0.total_cmp(&left.0));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, memory)| memory)
        .collect()
}

/// One hit's recall weight, when the memory is worth recalling at all.
fn scored_hit(hit: &IndexHit) -> Option<(f64, Recalled)> {
    let metadata = storage::hit_metadata(hit);
    if metadata.importance < storage::MIN_RECALL_IMPORTANCE || metadata.replaced {
        return None;
    }
    let relevance = f64::from(hit.score).clamp(0.0, 1.0);
    let decay = decay(
        metadata.importance,
        storage::age_hours(&metadata.created_at),
    );
    let recency = 1.0 / (1.0 + storage::age_hours(&metadata.last_accessed_at) / RECENCY_HOURS);
    let weight = decay * relevance * (metadata.importance / storage::MAX_IMPORTANCE) * recency;
    (weight > 0.0).then(|| {
        (
            weight,
            Recalled {
                id: hit.id.clone(),
                text: hit.text.clone(),
            },
        )
    })
}

/// How much a memory of `importance` has faded after `age_hours`: a memory the
/// person cared about keeps its weight far longer than a passing note.
fn decay(importance: f64, age_hours: f64) -> f64 {
    let half_life = 24.0 * (1.0 + importance.clamp(0.0, storage::MAX_IMPORTANCE));
    0.5_f64.powf(age_hours / half_life)
}

/// The query embedding, or `None` when the model answers nothing within
/// [`EMBEDDING_TIMEOUT`]: recall then falls back to the full-text side.
async fn query_embedding(context: &Arc<dyn HostContext>, text: &str) -> Option<(Vec<f32>, String)> {
    let request = EmbeddingRequest {
        model: EMBEDDING_SLOT.to_owned(),
        input: vec![text.to_owned()],
        purpose: EmbeddingPurpose::Query,
        priority: ModelPriority::Interactive,
        local_only: false,
    };
    let Ok(answer) =
        tokio::time::timeout(EMBEDDING_TIMEOUT, context.model_embedding(request)).await
    else {
        tracing::debug!("ene.memory recalls by text while the embedding model is slow");
        return None;
    };
    match answer {
        Ok(response) => first_vector(response),
        Err(error) => {
            tracing::debug!(%error, "ene.memory carries on without an embedding");
            None
        }
    }
}

/// One text's embedding through the declared slot, or `None` when no embedding
/// model answers: every caller falls back to the full-text side, never failing.
pub(crate) async fn embed(
    context: &Arc<dyn HostContext>,
    text: &str,
    purpose: EmbeddingPurpose,
) -> Option<(Vec<f32>, String)> {
    let request = EmbeddingRequest {
        model: EMBEDDING_SLOT.to_owned(),
        input: vec![text.to_owned()],
        purpose,
        priority: ModelPriority::Interactive,
        local_only: false,
    };
    match context.model_embedding(request).await {
        Ok(response) => first_vector(response),
        Err(error) => {
            tracing::debug!(%error, "ene.memory carries on without an embedding");
            None
        }
    }
}

/// The first vector of an embedding answer, with its space.
pub(crate) fn first_vector(response: EmbeddingResponse) -> Option<(Vec<f32>, String)> {
    let EmbeddingResponse {
        vectors, space_id, ..
    } = response;
    vectors.into_iter().next().map(|vector| (vector, space_id))
}

/// `text` when it holds anything, so an empty contribution stays absent instead
/// of adding a blank slot to the prompt.
fn non_empty(text: String) -> Option<String> {
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}
