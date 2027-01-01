//! The background compaction: one chunk of the range, thought out first and
//! written once.
//!
//! The host owns the cursor, hands this hook one chunk of the range and moves on
//! only once the hook answers `Ok`, offering the same chunk again after an `Err`.
//! A chunk may arrive twice after a crash, so nothing here keeps a watermark: a
//! memory the store already holds from the same messages is skipped.
//!
//! Every model call — the reflection, the embeddings, the premise merge, Slow
//! Reflection — runs before anything is written, and one check of both erase
//! counters afterwards decides whether any of it may be written. An erase that
//! lands while a model call is in flight also cancels that call at once, over
//! the host's erase watch, so a hung reflection never holds the chunk hostage
//! and never writes back what the person erased.
//!
//! The reflection call and its prompt live in [`prompt`], the planning and
//! writes in [`apply`], and Slow Reflection in [`growth`].

mod apply;
mod growth;
mod prompt;

use std::collections::BTreeSet;

use anyhow::Result;
use ene_domain::id::CompanionId;
use ene_plugin_abi::hooks::OnCompactInput;
use ene_plugin_abi::host::{HostContext, IndexHit};

use self::prompt::{Planned, Reflection};
use crate::plugin::MemorySession;
use crate::recall;
use crate::settings::Settings;
use crate::storage::{self, GrowthRecord, MindRecord, Premise, PremiseRecord};

/// How many memories the chunk's own words bring back for the reflection.
const RELATED_MEMORIES: usize = 8;
/// How many of the last shown memories the reflection is handed back.
const RECENT_INJECTED: usize = 20;
/// How many characters of the chunk are used as its search text.
const CHUNK_QUERY_CHARS: usize = 1_000;

/// Runs the compaction of one chunk of one message range.
pub(crate) async fn on_compact(session: &MemorySession, input: OnCompactInput) -> Result<()> {
    let context = session.host();
    let companion = input.companion_id.clone();
    let settings = session.settings();
    let read_at = erase_counts(context, &*session.erasures.lock().await)?;
    let before = Snapshot::read(session, context, &companion).await?;
    let shown = shown_memories(context, &companion, &input, &before.injected).await;

    // Think, without writing anything: a model that cannot be reached answers
    // `Err`, so the host offers the range again instead of losing it. An erase
    // that lands while a model call is in flight cancels the stale call at once
    // and answers `Ok` without writing any of it.
    let mut watch = context.erase_watch();
    // The generation `read_at` already holds is accounted for: only a bump from
    // here on interrupts the thinking. An erase that landed while the snapshot
    // was read is caught here — marked seen it would be missed, and the stale
    // call would run on — instead of being waved through.
    let current = {
        let current = watch.borrow_and_update().map_err(|error| {
            anyhow::anyhow!("the host closed the erase generation it was pushing: {error}")
        })?;
        *current
    };
    if current != read_at.0 {
        return Ok(());
    }
    let (reflection, memories, premises) = tokio::select! {
        thought = think(context, &companion, &input, settings, &before, &shown) => thought?,
        changed = watch.changed() => {
            return match changed {
                Ok(()) => Ok(()),
                Err(error) => Err(anyhow::anyhow!(
                    "the host closed the erase generation it was pushing: {error}"
                )),
            };
        }
    };

    // An erase since the start throws all of it away, and one that comes now waits
    // until these writes are done, then takes them too.
    let erasures = session.erasures.lock().await;
    if erase_counts(context, &erasures)? != read_at {
        return Ok(());
    }

    // Write, each record only where the person did not edit it meanwhile.
    let now = storage::now_iso8601();
    if let Some(reflection) = &reflection {
        apply::store_memories(context, &companion, &memories, &now).await?;
        apply::confirm_usage(context, &before.injected, &reflection.used_memory_ids, &now).await?;
        apply::update_mind(
            context,
            &companion,
            before.mind.as_ref(),
            reflection.mind.as_ref(),
            &now,
        )
        .await?;
        apply::write_premises(session, context, &premises, &before, &now).await?;
        // Everything this chunk's reflection was shown has now been settled, so
        // those ids are no longer eligible for `used_memory_ids`.
        session.update_companion(&companion, |state| state.clear_injected(&before.injected));
    }
    settle(context, &companion, &now).await?;
    drop(erasures);

    // Only now, with the chunk settled: a slow model may cost the growth of this
    // round, never the chunk.
    let settled = before.reflection.compaction_count.saturating_add(1);
    if growth::slow_reflection_due(&before.reflection, settled, settings) {
        growth::reflect_slowly(session, context, &companion, &before.growth, read_at).await?;
    }
    if reflection.is_none() {
        return Ok(());
    }
    recall::refresh_after_compaction(session, context, &companion).await
}

/// Thinks one chunk through, writing nothing: the reflection, the memories it
/// prepared and the premise memos it fitted. Every model call of the chunk runs
/// in here, so an erase that lands mid-thought cancels all of them at once.
async fn think(
    context: &HostContext,
    companion: &CompanionId,
    input: &OnCompactInput,
    settings: Settings,
    before: &Snapshot,
    shown: &[ShownMemory],
) -> Result<(Option<Reflection>, Vec<Planned>, Vec<(Premise, String)>)> {
    let reflection = prompt::reflect(context, companion, input, settings, before, shown).await?;
    let (memories, premises) = match &reflection {
        Some(reflection) => (
            apply::prepared(context, companion, reflection).await,
            apply::fitted_premises(context, companion, settings, reflection).await,
        ),
        None => (Vec::new(), Vec::new()),
    };
    Ok((reflection, memories, premises))
}

/// The host's erase generation and this session's own erase count; either moves
/// on an erase. A generation the host can no longer push is an error, never a
/// made-up `0`: a plugin that read one would file its work as current and write
/// back what the person erased.
fn erase_counts(context: &HostContext, erasures: &u64) -> Result<(u64, u64)> {
    Ok((context.erase_generation()?, *erasures))
}

/// Counts one settled chunk, even when the answer was unreadable, so the host
/// does not offer it again and the same range is not learned twice.
async fn settle(context: &HostContext, companion: &CompanionId, now: &str) -> Result<()> {
    storage::change::<storage::ReflectionState>(
        context,
        &storage::reflection_key(companion),
        |current| {
            let mut next = current.cloned().unwrap_or_default();
            next.compaction_count = next.compaction_count.saturating_add(1);
            // The days run from the first settled chunk of a stretch; only a
            // Slow Reflection that succeeded moves that clock again.
            next.last_reflection_at
                .get_or_insert_with(|| now.to_owned());
            Some(next)
        },
    )
    .await?;
    Ok(())
}

/// What the store held when the reflection started, so a later write can tell
/// whether the person edited the same record in the meantime.
struct Snapshot {
    premise_shared: PremiseRecord,
    premise_companion: PremiseRecord,
    growth: GrowthRecord,
    mind: Option<MindRecord>,
    reflection: storage::ReflectionState,
    injected: BTreeSet<String>,
}

impl Snapshot {
    async fn read(
        session: &MemorySession,
        context: &HostContext,
        companion: &CompanionId,
    ) -> Result<Self> {
        Ok(Self {
            premise_shared: Premise::Shared.load(context).await?,
            premise_companion: Premise::Companion(companion.clone()).load(context).await?,
            growth: storage::load_growth(context, companion).await?,
            mind: storage::load_mind(context, companion).await?,
            reflection: storage::load_reflection_state(context, companion).await?,
            injected: session.companion_state(companion).injected(),
        })
    }

    /// One premise memo as it was read at the start.
    fn premise(&self, premise: &Premise) -> &PremiseRecord {
        match premise {
            Premise::Shared => &self.premise_shared,
            Premise::Companion(_) => &self.premise_companion,
        }
    }
}

/// One memory the reflection is shown, with the id it may name and who owns it.
#[derive(Clone, Debug, PartialEq)]
struct ShownMemory {
    id: String,
    owner: Option<CompanionId>,
    text: String,
}

/// The memories the reflection may replace or report as used: the ones the
/// chunk's own words bring back, and the ones the last turns showed. A memory a
/// later one replaced is history and is left out.
async fn shown_memories(
    context: &HostContext,
    companion: &CompanionId,
    input: &OnCompactInput,
    injected: &BTreeSet<String>,
) -> Vec<ShownMemory> {
    let mut shown: Vec<ShownMemory> = Vec::new();
    if let Some(query) = chunk_query(input)
        && let Ok(hits) =
            storage::search_memories(context, companion, Some(query), None, RELATED_MEMORIES).await
    {
        shown.extend(hits.iter().filter(|hit| !replaced(hit)).map(shown_memory));
    }
    for id in injected.iter().rev().take(RECENT_INJECTED).rev() {
        if shown.iter().any(|memory| &memory.id == id) {
            continue;
        }
        let Ok(Some(document)) = context.index_get(id).await else {
            continue;
        };
        if !storage::metadata_of(&document.metadata).replaced {
            shown.push(ShownMemory {
                id: document.id,
                owner: document.companion_id,
                text: document.text,
            });
        }
    }
    shown
}

/// Whether this hit is a memory a later one already replaced.
fn replaced(hit: &IndexHit) -> bool {
    storage::metadata_of(&hit.metadata).replaced
}

/// One index hit as a memory the reflection is shown.
fn shown_memory(hit: &IndexHit) -> ShownMemory {
    ShownMemory {
        id: hit.id.clone(),
        owner: hit.companion_id.clone(),
        text: hit.text.clone(),
    }
}

/// The text one chunk is searched by: its own words, bounded so a long range
/// does not become a long query.
fn chunk_query(input: &OnCompactInput) -> Option<String> {
    let joined = input
        .messages
        .iter()
        .map(|message| message.text.trim())
        .collect::<Vec<_>>()
        .join(" ");
    let bounded: String = joined.chars().take(CHUNK_QUERY_CHARS).collect();
    (!bounded.trim().is_empty()).then_some(bounded)
}
