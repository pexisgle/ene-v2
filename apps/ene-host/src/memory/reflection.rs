//! Reflection: a model folds the older part of a long conversation into its
//! summary, and answers the facts it held and what it changed in the
//! companion's mind.
//!
//! It reads and asks away from the actor, and only its end touches the state.
//! A memory or a mind that changed while it was asked keeps that change.

use super::{
    MemoryRow, insert,
    recall::{Reach, worded},
    stated,
};
use crate::{
    actor::{Actor, now},
    agent::TurnUsage,
    journal::{self, Summary},
    model::Model,
    store,
};
use anyhow::{Context as _, Result};
use ene_core::{
    memory::resembles_memory,
    mind::MindPatch,
    reflection::{Fact, Reflection, batches, topic, window},
};
use ene_rpc::{self as w, model_selection::Role};
use serde_json::json;
use sqlx::{SqliteConnection, SqlitePool};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// How long the model may take over one batch.
const TIMEOUT: Duration = Duration::from_secs(45);

/// The most messages one reflection reads: what it folds never reaches past its
/// model's budget, so this only bounds a transcript no budget could hold.
const MAX_MESSAGES: u32 = 1_024;

/// The most memories the model is shown.
const MAX_MEMORIES: usize = 20;

/// The part of the model's budget its instructions, the memories and the mind
/// take, and the least left for the conversation.
const PROMPT_ROOM: usize = 6_000;
const MIN_CONVERSATION: usize = 1_000;

/// What the model was shown, which its answer holds for as long as it stands.
#[derive(Default)]
struct Shown {
    /// The first and last journal place the summary covers.
    first: u64,
    through: u64,
    mind_revision: i64,
    /// The memories the conversation's own prompts carried, by revision.
    injected: HashMap<String, i64>,
    /// The memories listed for the model, by revision.
    memories: HashMap<String, i64>,
}

/// Reflects on a conversation once a turn of it has spent most of its budget,
/// unless its companion already does or has no model to do it with.
pub(crate) async fn after_turn(actor: &mut Actor, companion: &str, usage: TurnUsage) -> Result<()> {
    if usage.tokens < usage.budget.saturating_mul(2) / 3
        || actor.conversations.reflecting.contains_key(companion)
    {
        return Ok(());
    }
    let companion = actor.companion(companion).await?;
    let Ok(assignment) = actor.assigned(Some(&companion), Role::Reflection).await else {
        return Ok(());
    };
    let companion = companion.id;
    let cancel = actor.host.shutdown.child_token();
    actor
        .conversations
        .reflecting
        .insert(companion.clone(), cancel.clone().drop_guard());
    let (host, db) = (actor.host.clone(), actor.db.clone());
    actor.jobs.spawn(async move {
        let folding = async {
            let model = assignment.open().await?;
            fold(&model, &db, &companion).await
        };
        let Some(folded) = cancel.run_until_cancelled(folding).await else {
            return;
        };
        let _closed = host
            .call(async move |actor| finish(actor, &companion, &cancel, folded).await)
            .await;
    });
    Ok(())
}

/// Has the model fold what is old enough of the conversation; `None` when
/// nothing is.
async fn fold(
    model: &Model,
    db: &SqlitePool,
    companion: &str,
) -> Result<Option<(Shown, Reflection)>> {
    let mut read = db.acquire().await?;
    let entries = journal::unsummarized(&mut read, companion, MAX_MESSAGES).await?;
    let mut messages: Vec<_> = entries.iter().map(|entry| entry.message.clone()).collect();
    let budget = model
        .budget()
        .saturating_sub(PROMPT_ROOM)
        .max(MIN_CONVERSATION);
    messages.truncate(window(&messages, budget));
    let covered = &entries[..messages.len()];
    let (Some(first), Some(last)) = (covered.first(), covered.last()) else {
        return Ok(None);
    };
    let places = first.position..=last.position;
    let summary = journal::summary(&mut read, companion).await?;
    let mind: w::Mind = store::get(&mut read, companion).await?.unwrap_or_default();
    let injected = journal::injected(&mut read, companion, places.clone()).await?;
    let memories = memories(&mut read, companion, &topic(&messages)).await?;
    drop(read);

    let listed: Vec<_> = memories
        .iter()
        .map(|memory| {
            json!({
                "id": memory.id,
                "revision": memory.revision,
                "importance": memory.importance,
                "text": memory.text,
                "forgotten": memory.importance <= 1,
            })
        })
        .collect();
    let mut folded = Reflection {
        summary: summary.text,
        ..Default::default()
    };
    for batch in batches(messages, budget) {
        let input = json!({
            "previous_summary": folded.summary,
            "conversation": batch,
            "mind": mind,
            "injected_memory_ids": injected.keys().collect::<Vec<_>>(),
            "existing_memories": listed,
        })
        .to_string();
        let answer = tokio::time::timeout(TIMEOUT, model.text(Reflection::PROMPT, &input))
            .await
            .context("reflection timed out")??;
        folded.merge(Reflection::parse_reply(&answer)?);
    }
    let shown = Shown {
        first: *places.start(),
        through: *places.end(),
        mind_revision: mind.revision,
        injected,
        memories: memories
            .into_iter()
            .map(|memory| (memory.id, memory.revision))
            .collect(),
    };
    Ok(Some((shown, folded)))
}

/// Ends one reflection. A cancelled one writes nothing, since what it read is
/// gone, and one that failed still frees the companion for the next.
async fn finish(
    actor: &mut Actor,
    companion: &str,
    cancel: &CancellationToken,
    folded: Result<Option<(Shown, Reflection)>>,
) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    actor.conversations.reflecting.remove(companion);
    match folded {
        Ok(Some((shown, reflection))) => commit(actor, companion, &shown, reflection).await,
        Ok(None) => Ok(()),
        Err(_) => {
            // The error may quote the conversation, so it stays out of the log.
            tracing::debug!(%companion, "a reflection failed");
            Ok(())
        }
    }
}

/// Keeps what a reflection answered: the summary, and whichever of its facts and
/// mind changes still apply.
async fn commit(
    actor: &mut Actor,
    companion: &str,
    shown: &Shown,
    reflection: Reflection,
) -> Result<()> {
    let provenance = format!("conversation:{}:{}", shown.first, shown.through);
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    for fact in reflection.facts {
        add_fact(&mut tx, companion, fact, &shown.memories, &provenance).await?;
    }
    for id in reflection.cited_memories {
        if let Some(revision) = shown.injected.get(&id) {
            sqlx::query("UPDATE memories SET last_used=unixepoch() WHERE id=? AND revision=? AND importance>=2 AND (companion_id=? OR shared=1)")
                .bind(&id).bind(revision).bind(companion).execute(&mut *tx).await?;
        }
    }
    let summary = Summary {
        through: shown.through,
        text: reflection.summary,
    };
    journal::summarize(&mut tx, companion, &summary).await?;
    if let Some(patch) = reflection.mind.filter(|patch| !patch.is_empty()) {
        let mind: w::Mind = store::get(&mut tx, companion).await?.unwrap_or_default();
        if mind.revision == shown.mind_revision {
            store::put(&mut tx, companion, &patched(mind, patch)).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// The memories a reflection may correct: the ones its conversation is about,
/// then the forgotten and the recent ones.
async fn memories(
    db: &mut SqliteConnection,
    companion: &str,
    topic: &str,
) -> Result<Vec<MemoryRow>> {
    let mut rows = worded(db, companion, topic, Reach::Kept).await?;
    let recent: Vec<MemoryRow> = sqlx::query_as(
        "SELECT * FROM memories WHERE companion_id=? OR shared=1
         ORDER BY (importance<=1) DESC,updated_at DESC LIMIT 40",
    )
    .bind(companion)
    .fetch_all(db)
    .await?;
    let found: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
    rows.extend(recent.into_iter().filter(|row| !found.contains(&row.id)));
    rows.truncate(MAX_MEMORIES);
    Ok(rows)
}

/// Keeps one fact, unless it says nothing new, brings back what was forgotten or
/// corrects a memory that changed since.
async fn add_fact(
    db: &mut SqliteConnection,
    companion: &str,
    fact: Fact,
    shown: &HashMap<String, i64>,
    provenance: &str,
) -> Result<()> {
    let importance = u32::from(fact.importance);
    let stated = stated(
        companion,
        fact.shared,
        Some(w::MemoryFact {
            text: fact.text,
            importance,
            provenance: provenance.into(),
            ..Default::default()
        }),
    );
    let Some(memory) = stated.ok().filter(|_| importance >= 2) else {
        return Ok(());
    };
    let corrected = fact.supersedes.filter(|id| !id.trim().is_empty());
    let applies = match &corrected {
        Some(id) => stands(db, companion, id, shown.get(id)).await?,
        None => is_news(db, companion, &memory.text).await?,
    };
    if applies {
        insert(db, &memory, corrected.as_deref()).await?;
    }
    Ok(())
}

/// Whether the memory `id` is still the one the model was shown at `revision`.
async fn stands(
    db: &mut SqliteConnection,
    companion: &str,
    id: &str,
    revision: Option<&i64>,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM memories WHERE id=? AND revision=?
         AND (companion_id=? OR shared=1) AND recallable)",
    )
    .bind(id)
    .bind(revision)
    .bind(companion)
    .fetch_one(db)
    .await?)
}

/// Whether nothing remembered says `text`, and nothing forgotten resembles it.
async fn is_news(db: &mut SqliteConnection, companion: &str, text: &str) -> Result<bool> {
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM memories
         WHERE (companion_id=? OR shared=1) AND lower(trim(text))=lower(?))",
    )
    .bind(companion)
    .bind(text)
    .fetch_one(&mut *db)
    .await?;
    let forgotten: Vec<String> = sqlx::query_scalar(
        "SELECT text FROM memories WHERE (companion_id=? OR shared=1) AND importance<=1
         ORDER BY updated_at DESC LIMIT 200",
    )
    .bind(companion)
    .fetch_all(db)
    .await?;
    Ok(!known && !forgotten.iter().any(|old| resembles_memory(old, text)))
}

/// The next revision of `mind`, with the areas `patch` names replaced.
fn patched(mind: w::Mind, patch: MindPatch) -> w::Mind {
    w::Mind {
        revision: mind.revision + 1,
        emotion: patch.emotion.unwrap_or(mind.emotion),
        relationship: patch.relationship.unwrap_or(mind.relationship),
        tendencies: patch.tendencies.unwrap_or(mind.tendencies),
        interests: patch.interests.unwrap_or(mind.interests),
        observed_at: now(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        memory::{change, erase, mind, put_mind},
        testing::{
            Reply, Scripted, TestActor, TestHost, correct, erasure, forget, found, holds, remember,
        },
    };
    use ene_core::conversation::{Message, Role as Speaker};

    fn fact(text: &str, importance: u8, supersedes: Option<&w::Memory>) -> Fact {
        Fact {
            text: text.into(),
            importance,
            shared: false,
            supersedes: supersedes.map(|memory| memory.id.clone()),
        }
    }

    fn folded(facts: Vec<Fact>, mind: Option<MindPatch>) -> Reflection {
        Reflection {
            summary: "We talked.".into(),
            facts,
            mind,
            cited_memories: Vec::new(),
        }
    }

    /// What a model shown `memory` at its present revision was shown.
    fn shown(memory: &w::Memory) -> Shown {
        Shown {
            first: 1,
            through: 1,
            memories: HashMap::from([(memory.id.clone(), memory.revision)]),
            ..Default::default()
        }
    }

    async fn feel(actor: &mut Actor, mind: w::Mind) -> Result<w::Mind> {
        let change = w::MindChange {
            companion_id: "ene".into(),
            mind: mind.into(),
            ..Default::default()
        };
        put_mind(actor, change).await
    }

    #[tokio::test]
    async fn a_mind_that_changed_since_keeps_its_change_and_the_rest_is_kept() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let mood = w::Mind {
            emotion: "calm".into(),
            ..Default::default()
        };
        let current = feel(actor, mood).await?;
        let stale = Shown {
            first: 1,
            through: 2,
            mind_revision: current.revision - 1,
            ..Default::default()
        };
        let sad = MindPatch {
            emotion: Some("sad".into()),
            ..Default::default()
        };
        let facts = vec![fact("利用者は紅茶が好き", 5, None)];
        commit(actor, "ene", &stale, folded(facts, Some(sad))).await?;
        assert_eq!(found(actor, "紅茶").await?.len(), 1, "the fact is kept");
        let summary = journal::summary(&mut *actor.db.acquire().await?, "ene").await?;
        assert_eq!((summary.through, &*summary.text), (2, "We talked."));
        assert_eq!(mind(actor, "ene").await?, current);
        Ok(())
    }

    #[tokio::test]
    async fn a_mind_keeps_the_fields_a_patch_does_not_name() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let before = w::Mind {
            emotion: "calm".into(),
            relationship: "trusted colleague".into(),
            tendencies: vec!["careful".into()],
            interests: vec!["tea".into()],
            ..Default::default()
        };
        let before = feel(actor, before).await?;
        let seen = |revision| Shown {
            mind_revision: revision,
            ..Default::default()
        };
        let cheerful = MindPatch {
            emotion: Some("cheerful".into()),
            ..Default::default()
        };
        let reflection = folded(Vec::new(), Some(cheerful));
        commit(actor, "ene", &seen(before.revision), reflection).await?;
        let after = mind(actor, "ene").await?;
        let expected = w::Mind {
            revision: before.revision + 1,
            emotion: "cheerful".into(),
            observed_at: after.observed_at,
            ..before
        };
        assert_eq!(after, expected);
        let empty = folded(Vec::new(), Some(MindPatch::default()));
        commit(actor, "ene", &seen(after.revision), empty).await?;
        assert_eq!(mind(actor, "ene").await?, after, "nothing was named");
        Ok(())
    }

    #[tokio::test]
    async fn a_forgotten_memory_is_not_brought_back() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let memory = change(actor, remember("利用者は紅茶が好き", 5)).await?;
        change(actor, forget(&memory)).await?;
        let facts = vec![
            // A paraphrase of it, a correction of it, and something else.
            fact("利用者は紅茶が好きです", 6, None),
            fact("全く違う事実", 4, Some(&memory)),
            fact("新しい事実", 3, None),
        ];
        commit(actor, "ene", &shown(&memory), folded(facts, None)).await?;
        let kept = found(actor, "利用者は紅茶が好き").await?;
        let kept: Vec<_> = kept
            .iter()
            .map(|row| (&*row.text, row.importance))
            .collect();
        assert_eq!(kept, [("利用者は紅茶が好き", 0)]);
        assert_eq!(found(actor, "全く違う事実").await?, []);
        assert_eq!(found(actor, "新しい事実").await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_fact_replaces_the_memory_it_corrects() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let tea = change(actor, remember("利用者は紅茶が好き", 7)).await?;
        let facts = vec![fact("利用者は緑茶が好き", 6, Some(&tea))];
        commit(actor, "ene", &shown(&tea), folded(facts, None)).await?;
        let new = found(actor, "緑茶").await?.remove(0);
        assert_eq!(new.text, "利用者は緑茶が好き");
        let old = found(actor, "紅茶").await?;
        let old = old
            .iter()
            .find(|memory| memory.id == tea.id)
            .context("tea")?;
        assert_eq!(old.superseded_by, new.id);
        assert_eq!((old.importance, old.revision), (2, 2));
        Ok(())
    }

    #[tokio::test]
    async fn a_memory_corrected_since_keeps_its_correction() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let red = change(actor, remember("The favorite color is red.", 5)).await?;
        change(actor, correct(&red, "The favorite color is blue.")).await?;
        let facts = vec![fact("The favorite color is orange.", 5, Some(&red))];
        commit(actor, "ene", &shown(&red), folded(facts, None)).await?;
        assert_eq!(found(actor, "orange").await?, []);
        assert_eq!(found(actor, "blue").await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_erased_memory_leaves_nothing_to_correct() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let memory = change(actor, remember("利用者は紅茶が好き", 5)).await?;
        erase(actor, erasure(&memory)).await?;
        let facts = vec![fact("利用者は緑茶が好き", 6, Some(&memory))];
        commit(actor, "ene", &shown(&memory), folded(facts, None)).await?;
        assert_eq!(found(actor, "緑茶").await?, []);
        Ok(())
    }

    /// What a reflection read is gone once the history is erased, so the erased
    /// history stays erased.
    #[tokio::test]
    async fn erasing_the_history_ends_a_running_reflection() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let cancel = actor.host.shutdown.child_token();
        let running = &mut actor.conversations.reflecting;
        running.insert("ene".into(), cancel.clone().drop_guard());
        crate::server::history::erase(actor).await?;
        assert!(actor.conversations.reflecting.is_empty());
        let shown = Shown {
            first: 1,
            through: 2,
            ..Default::default()
        };
        let answered = Ok(Some((shown, folded(Vec::new(), None))));
        finish(actor, "ene", &cancel, answered).await?;
        let summary = journal::summary(&mut *actor.db.acquire().await?, "ene").await?;
        assert_eq!(summary.through, 0);
        Ok(())
    }

    /// A turn that spent most of its budget has its older messages folded by the
    /// model, which is shown no tool call.
    #[tokio::test]
    async fn a_long_conversation_is_folded_after_a_turn() -> Result<()> {
        let models = Scripted::start().await?;
        let answer = json!({
            "summary": "They drank tea.",
            "facts": [{"text": "利用者は紅茶が好き", "importance": 5, "shared": false}],
        });
        models.answer(Role::Reflection, [Reply::say(answer.to_string())]);
        let host = TestHost::with(&models, &[Role::Reflection]).await?;
        let usage = |tokens| TurnUsage { budget: 9, tokens };
        host.call(async move |actor| {
            for (place, role) in [Speaker::User, Speaker::Action]
                .into_iter()
                .chain([Speaker::User; 4])
                .enumerate()
            {
                let turn = place.saturating_sub(1).to_string();
                let message = Message {
                    id: format!("message-{place}"),
                    turn_id: turn,
                    role,
                    text: format!("said at {place}"),
                    time: 0,
                };
                actor.append_message("ene", message, None).await?;
            }
            after_turn(actor, "ene", usage(5)).await?;
            assert!(actor.conversations.reflecting.is_empty(), "room is left");
            after_turn(actor, "ene", usage(6)).await?;
            assert!(actor.conversations.reflecting.contains_key("ene"));
            Ok(())
        })
        .await?;
        let asked = models.until_asked(Role::Reflection, 1).await?;
        let request = serde_json::to_string(&asked[0].body)?;
        assert!(request.contains("said at 0"));
        assert!(!request.contains("said at 1"), "a tool call is not read");
        assert!(!request.contains("said at 2"), "the latest are left alone");
        holds(async || {
            host.call(async |actor| Ok(actor.conversations.reflecting.is_empty()))
                .await
        })
        .await?;
        host.call(async move |actor| {
            let summary = journal::summary(&mut *actor.db.acquire().await?, "ene").await?;
            assert_eq!((summary.through, &*summary.text), (2, "They drank tea."));
            assert_eq!(found(actor, "紅茶").await?.len(), 1);
            Ok(())
        })
        .await?;
        Ok(())
    }
}
