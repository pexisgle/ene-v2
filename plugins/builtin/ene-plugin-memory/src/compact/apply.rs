//! What the reflection asked for, checked against what the model was shown and
//! what the store already holds, and the writes that apply it: the memories,
//! their embeddings and replacements, the `Mind` patch and the premise memos,
//! each written only where the person did not edit the record meanwhile.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{Result, bail};
use ene_domain::id::{CompanionId, MessageId};
use ene_domain::types::{EmbeddingPurpose, ModelPriority};
use ene_plugin_abi::actions::MindState;
use ene_plugin_abi::hooks::OnCompactInput;
use ene_plugin_abi::host::HostContext;
use ene_plugin_abi::model::{EmbeddingRequest, Message};

use super::prompt::{
    ExtractedMemory, MemoryAnswer, MindPatch, Planned, Reflection, ReflectionAnswer, language_call,
};
use super::{ShownMemory, Snapshot};
use crate::EMBEDDING_SLOT;
use crate::plugin::MemoryPlugin;
use crate::settings::{Settings, SharedPolicy};
use crate::storage::{self, MemoryMetadata, MindRecord, Premise, PremiseRecord};

/// How many candidates one duplicate check reads.
const DUPLICATE_CANDIDATES: usize = 8;

/// The reflection as this hook will use it: only the ids that are in the chunk
/// are sources, only the memories the model was shown may be replaced, and only
/// the ones this companion was shown may be reported as used.
pub(super) fn planned(
    answer: ReflectionAnswer,
    companion: &CompanionId,
    input: &OnCompactInput,
    shown: &[ShownMemory],
    injected: &BTreeSet<String>,
    policy: SharedPolicy,
) -> Reflection {
    let chunk: BTreeSet<MessageId> = input
        .messages
        .iter()
        .map(|message| message.id.clone())
        .collect();
    let mut memories = Vec::new();
    for memory in answer.memories {
        let memory = match memory {
            MemoryAnswer::Text(text) => ExtractedMemory {
                text,
                ..ExtractedMemory::default()
            },
            MemoryAnswer::Full(memory) => memory,
        };
        if memory.text.trim().is_empty() {
            continue;
        }
        let shared = memory.scope.as_deref() == Some("shared") && policy.shares();
        // A memory the model was shown may be replaced, as long as this one may
        // be written where the old one lives: a shared fact belongs to every
        // companion, so only a shared memory may replace it.
        let replaces = memory
            .supersedes
            .into_iter()
            .filter(|id| may_replace(shown, companion, policy, id, shared))
            .collect();
        memories.push(Planned {
            text: memory.text.trim().to_owned(),
            importance: memory
                .importance
                .unwrap_or(storage::DEFAULT_IMPORTANCE)
                .clamp(0.0, storage::MAX_IMPORTANCE),
            shared,
            sources: memory
                .source_message_ids
                .iter()
                .map(|id| MessageId::from(id.as_str()))
                .filter(|id| chunk.contains(id))
                .collect(),
            replaces,
            embedding: None,
        });
    }
    Reflection {
        memories,
        mind: answer.mind,
        premise_shared: non_empty(answer.premise_shared),
        premise_companion: non_empty(answer.premise_companion),
        used_memory_ids: answer
            .used_memory_ids
            .iter()
            .filter(|id| injected.contains(*id))
            .cloned()
            .collect(),
    }
}

/// One memo or facet the answer named, when it holds anything.
fn non_empty(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Whether the answer may replace this memory: it was shown to the model, and it
/// belongs to this companion or to the shared set it may write.
fn may_replace(
    shown: &[ShownMemory],
    companion: &CompanionId,
    policy: SharedPolicy,
    id: &str,
    replacement_is_shared: bool,
) -> bool {
    shown.iter().any(|memory| {
        memory.id == id
            && match &memory.owner {
                Some(owner) => owner == companion,
                None => policy.shares() && replacement_is_shared,
            }
    })
}

/// The memories of one reflection, deduplicated against the store and embedded.
pub(super) async fn prepared(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    reflection: &Reflection,
) -> Vec<Planned> {
    let mut prepared: Vec<Planned> = Vec::new();
    for memory in &reflection.memories {
        if !stored_already(context, companion, memory).await {
            prepared.push(Planned {
                text: storage::clamp_chars(&memory.text, storage::MEMORY_TEXT_BUDGET),
                ..memory.clone()
            });
        }
    }
    if prepared.is_empty() {
        return prepared;
    }
    let texts: Vec<String> = prepared.iter().map(|memory| memory.text.clone()).collect();
    let embeddings = document_embeddings(context, &texts).await;
    for (memory, embedding) in prepared.iter_mut().zip(embeddings) {
        memory.embedding = embedding;
    }
    prepared
}

/// Whether the store already holds this memory: the same normalized text built
/// from the same messages, so a chunk the host offers twice adds nothing.
async fn stored_already(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    memory: &Planned,
) -> bool {
    let Ok(hits) = storage::search_memories(
        context,
        companion,
        Some(memory.text.clone()),
        None,
        DUPLICATE_CANDIDATES,
    )
    .await
    else {
        return false;
    };
    let text = normalized(&memory.text);
    let sources = identifiers(&memory.sources);
    hits.iter().any(|hit| {
        normalized(&hit.text) == text
            && identifiers(&storage::metadata_of(&hit.metadata).source_message_ids) == sources
    })
}

/// One text as a duplicate is judged: trimmed, its whitespace runs collapsed and
/// its letters folded, so only a difference in wording counts.
fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// One message id set, comparable whatever order it was written in.
fn identifiers(ids: &[MessageId]) -> BTreeSet<String> {
    ids.iter().map(|id| id.as_str().to_owned()).collect()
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

/// Stores the memories the reflection extracted, marking the ones they replace:
/// a replaced memory stays as history and the correction is what is recalled.
pub(super) async fn store_memories(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    memories: &[Planned],
    now: &str,
) -> Result<()> {
    for memory in memories {
        let owner = (!memory.shared).then(|| companion.clone());
        let metadata = MemoryMetadata::fresh(memory.importance, memory.sources.clone(), now);
        let document = storage::memory_document(
            &uuid::Uuid::now_v7().to_string(),
            owner,
            &memory.text,
            &metadata,
            memory.embedding.clone(),
        )?;
        context.index_put(document).await?;
        for id in &memory.replaces {
            storage::change_memory(context, id, |metadata| {
                metadata.importance = metadata.importance.min(storage::SUPERSEDED_IMPORTANCE);
                metadata.replaced = true;
                metadata.updated_at = now.to_owned();
            })
            .await?;
        }
    }
    Ok(())
}

/// Moves `last_accessed_at` only for memories both injected and confirmed used.
pub(super) async fn confirm_usage(
    context: &Arc<dyn HostContext>,
    injected: &BTreeSet<String>,
    used: &[String],
    now: &str,
) -> Result<()> {
    let mut touched = BTreeSet::new();
    for id in used {
        if !injected.contains(id) || !touched.insert(id.clone()) {
            continue;
        }
        storage::change_memory(context, id, |metadata| {
            metadata.last_accessed_at = now.to_owned();
        })
        .await?;
    }
    Ok(())
}

/// Writes the `Mind` the reflection refined, unless the person wrote the record
/// while the model thought: their revision, their `Mind`.
pub(super) async fn update_mind(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    before: Option<&MindRecord>,
    patch: Option<&MindPatch>,
    now: &str,
) -> Result<()> {
    let Some(patch) = patch else {
        return Ok(());
    };
    let read = before.map_or(0, |record| record.state.revision);
    let changed =
        storage::change::<MindRecord>(context, &storage::mind_key(companion), |current| {
            let current = current
                .cloned()
                .unwrap_or_else(|| MindRecord::new(storage::empty_mind(companion)));
            if current.state.revision != read {
                tracing::debug!(%companion, "ene.memory keeps the mind the person wrote");
                return None;
            }
            patched_mind(&current, patch, now)
        })
        .await?;
    if changed == storage::Change::Contended {
        bail!("ene.memory could not record a mind another writer kept changing");
    }
    Ok(())
}

/// The record to store for one reflection's `Mind`, or `None` when it would
/// change nothing. The facets are compared as the model was shown them — with an
/// emotion that has faded left out — so a faded emotion named again comes back
/// with a fresh stamp, while one the answer does not name stays faded.
fn patched_mind(current: &MindRecord, patch: &MindPatch, now: &str) -> Option<MindRecord> {
    let seen = current.view();
    let mut state = current.state.clone();
    // One facet the answer names as it should now read, or `None` when it names
    // nothing there or only repeats what the model was already shown.
    let named = |facet: &Option<String>, as_seen: &str| -> Option<String> {
        let text = facet.as_deref()?;
        (!text.is_empty() && text != as_seen).then(|| text.to_owned())
    };
    let emotion = named(&patch.emotion, &seen.emotion);
    let mut changed = emotion.is_some();
    if let Some(text) = &emotion {
        state.emotion = text.clone();
    }
    for (facet, as_seen, slot) in [
        (
            &patch.relationship,
            &seen.relationship,
            &mut state.relationship,
        ),
        (&patch.tendency, &seen.tendency, &mut state.tendency),
        (&patch.interest, &seen.interest, &mut state.interest),
    ] {
        if let Some(text) = named(facet, as_seen) {
            *slot = text;
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    Some(MindRecord {
        state: MindState {
            revision: current.state.revision.saturating_add(1),
            updated_at: now.to_owned(),
            ..state
        },
        // Only a reflection that names an emotion gives it a fresh clock, so
        // rewriting another facet never revives one that had faded.
        emotion_at: if emotion.is_some() {
            now.to_owned()
        } else {
            current.emotion_stamp().to_owned()
        },
    })
}

/// The premise texts the reflection rewrote, each within its budget and each
/// allowed by the person's sharing policy.
pub(super) async fn fitted_premises(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    settings: Settings,
    reflection: &Reflection,
) -> Vec<(Premise, String)> {
    let shared = reflection
        .premise_shared
        .as_ref()
        .filter(|_| settings.shared_policy.shares());
    let mut premises = Vec::new();
    for (premise, text) in [
        (Premise::Shared, shared),
        (
            Premise::Companion(companion.clone()),
            reflection.premise_companion.as_ref(),
        ),
    ] {
        let Some(text) = text else {
            continue;
        };
        match fit_premise(context, companion, text).await {
            Some(text) => premises.push((premise, text)),
            None => tracing::warn!(
                "ene.memory keeps a premise memo it could not bring within its limit"
            ),
        }
    }
    premises
}

/// Writes the premise memos the reflection rewrote, each only while the person
/// has not edited it meanwhile.
pub(super) async fn write_premises(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    premises: &[(Premise, String)],
    before: &Snapshot,
    now: &str,
) -> Result<()> {
    for (premise, text) in premises {
        let read = before.premise(premise).revision;
        let changed = storage::change::<PremiseRecord>(context, &premise.name(), |held| {
            (held.map_or(0, |held| held.revision) == read).then(|| PremiseRecord {
                text: text.clone(),
                updated_at: now.to_owned(),
                revision: read.saturating_add(1),
            })
        })
        .await?;
        match changed {
            // The shared memo is in every companion's cached head: the new text
            // rides in each tail until that companion's own compaction rebuilds
            // it. A memo the person edited meanwhile keeps theirs.
            storage::Change::Written => plugin.carry_premise(premise, text),
            storage::Change::Unchanged => {}
            storage::Change::Contended => {
                bail!("ene.memory could not record a premise memo another writer kept changing")
            }
        }
    }
    Ok(())
}

/// `text` as a premise memo, brought within its budget by one model merge when it
/// does not fit, or `None` when even that fails: the old memo then stays as it
/// was, since half a memo reads as a wrong fact.
async fn fit_premise(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    text: &str,
) -> Option<String> {
    let text = text.trim();
    if storage::fits(text, storage::PREMISE_BUDGET) {
        return Some(text.to_owned());
    }
    let system = format!(
        "次の前提メモを、事実を落とさずに {} 文字以内へまとめ直してください。\
本文だけを返し、前後に説明もコードブロックも付けません。",
        storage::PREMISE_BUDGET
    );
    let request = language_call(
        companion,
        vec![Message::system(system), Message::user(text.to_owned())],
        1_200,
    );
    let response = match context.model_language(request, None).await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(%error, "ene.memory keeps the premise memo it has");
            return None;
        }
    };
    let merged = response.text();
    let merged = merged.trim();
    (storage::fits(merged, storage::PREMISE_BUDGET) && !merged.is_empty())
        .then(|| merged.to_owned())
}
