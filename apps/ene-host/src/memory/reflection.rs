use super::{insert, search, validate_fact};
use crate::{
    actor::{Actor, id, now},
    error::invalid,
    store,
};
use anyhow::Result;
use ene_core::mind::{Fact, MindPatch, Reflection, resembles_memory};
use ene_rpc as w;
use sqlx::SqliteConnection;
use std::collections::{HashMap, HashSet};

pub(crate) struct ReflectionProgress {
    pub through: u64,
    pub mind_revision: i64,
    pub reflection: Reflection,
    pub visible: HashMap<String, i64>,
    pub existing_revisions: HashMap<String, i64>,
    pub provenance: String,
}

/// Sentences of one reflection window that reflection still has to write.
const CONTEXT_LIMIT: usize = 20;

/// Discard stale proposals independently of the summary and other changes.
pub(crate) async fn commit_reflection(
    actor: &mut Actor,
    companion: &str,
    progress: ReflectionProgress,
) -> Result<()> {
    let reflection = progress.reflection;
    if !reflection.has_valid_summary() {
        return Err(invalid("invalid summary"));
    }
    let patch = reflection.mind.filter(|patch| !patch.is_empty());
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    let current: w::Mind = store::get(&mut tx, "mind", companion)
        .await?
        .unwrap_or_default();
    let unchanged = current.revision == progress.mind_revision;
    for fact in reflection.facts.into_iter().take(Reflection::MAX_FACTS) {
        add_reflected_fact(
            &mut tx,
            companion,
            fact,
            &progress.existing_revisions,
            &progress.provenance,
        )
        .await?;
    }
    for key in reflection.cited_memories {
        if let Some(&revision) = progress.visible.get(&key) {
            sqlx::query("UPDATE memories SET last_used=unixepoch() WHERE id=? AND revision=? AND importance>=2 AND (companion_id=? OR shared=1)")
                .bind(&key).bind(revision).bind(companion).execute(&mut *tx).await?;
        }
    }
    let through = i64::try_from(progress.through)?;
    sqlx::query(
        "INSERT INTO reflection_checkpoints VALUES(?,?,?)
         ON CONFLICT(companion_id) DO UPDATE SET through=excluded.through,summary=excluded.summary
         WHERE excluded.through > reflection_checkpoints.through",
    )
    .bind(companion)
    .bind(through)
    .bind(&reflection.summary)
    .execute(&mut *tx)
    .await?;
    if unchanged && let Some(patch) = patch {
        store::put(
            &mut tx,
            "mind",
            companion,
            progress.mind_revision,
            &patched(&current, &patch),
        )
        .await?;
    }
    tx.commit().await?;
    actor.journal(companion).await?.restore_summary().await
}

/// Existing and forgotten memories the reflection window should see: an
/// explicit search over its own wording, then the companion's recent and
/// forgotten recollections so a correction can replace them.
pub(crate) async fn memories(
    actor: &Actor,
    companion: &str,
    query: &str,
) -> Result<Vec<w::Memory>> {
    let mut db = actor.db.acquire().await?;
    let mut rows = search(&mut db, companion, query, 0, CONTEXT_LIMIT as u32, true).await?;
    let mut seen: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
    if rows.len() < CONTEXT_LIMIT {
        let recent: Vec<super::MemoryRow> = sqlx::query_as(
            "SELECT m.id,m.companion_id,m.revision,m.shared,m.text,m.importance,m.provenance,m.superseded_by,m.last_used FROM memories m
             WHERE (m.companion_id=? OR m.shared=1) ORDER BY (m.importance<=1) DESC,m.updated_at DESC LIMIT 40",
        ).bind(companion).fetch_all(&mut *db).await?;
        for row in recent {
            if rows.len() >= CONTEXT_LIMIT {
                break;
            }
            if seen.insert(row.id.clone()) {
                rows.push(row);
            }
        }
    }
    Ok(rows.into_iter().map(Into::into).collect())
}

async fn add_reflected_fact(
    db: &mut SqliteConnection,
    companion: &str,
    fact: Fact,
    existing_revisions: &HashMap<String, i64>,
    provenance: &str,
) -> Result<()> {
    let text = fact.text.trim();
    if validate_fact(text, fact.importance.into()).is_err() || fact.importance < 2 {
        return Ok(());
    }
    let supersedes = fact
        .supersedes
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some(id) = supersedes {
        let Some(&revision) = existing_revisions.get(id) else {
            return Ok(());
        };
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE id=? AND revision=?
             AND (companion_id=? OR shared=1) AND importance>=2 AND superseded_by IS NULL)",
        )
        .bind(id)
        .bind(revision)
        .bind(companion)
        .fetch_one(&mut *db)
        .await?;
        if !current {
            return Ok(());
        }
    } else {
        let forgotten: Vec<String> = sqlx::query_scalar(
            "SELECT text FROM memories WHERE (companion_id=? OR shared=1) AND importance<=1 ORDER BY updated_at DESC LIMIT 200",
        ).bind(companion).fetch_all(&mut *db).await?;
        if forgotten
            .iter()
            .any(|previous| resembles_memory(previous, text))
        {
            return Ok(());
        }
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM memories WHERE (companion_id=? OR shared=1) AND lower(trim(text))=lower(?))",
        ).bind(companion).bind(text).fetch_one(&mut *db).await?;
        if exists {
            return Ok(());
        }
    }
    let memory = w::Memory {
        id: id(),
        companion_id: companion.into(),
        shared: fact.shared,
        revision: 1,
        text: text.into(),
        importance: fact.importance.into(),
        provenance: provenance.into(),
        ..Default::default()
    };
    insert(db, &memory, supersedes).await
}

/// Routes the patch through [`MindPatch::apply`] so the four evolving areas keep
/// one definition of what a partial update means.
fn patched(mind: &w::Mind, patch: &MindPatch) -> w::Mind {
    let mut state = ene_core::mind::Mind {
        emotion: mind.emotion.clone(),
        relationship: mind.relationship.clone(),
        tendencies: mind.tendencies.clone(),
        interests: mind.interests.clone(),
        observed_at: mind.observed_at,
    };
    patch.apply(&mut state);
    w::Mind {
        revision: mind.revision + 1,
        emotion: state.emotion,
        relationship: state.relationship,
        tendencies: state.tendencies,
        interests: state.interests,
        observed_at: now(),
        ..Default::default()
    }
}
