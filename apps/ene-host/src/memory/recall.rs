//! Which memories answer a question: the ones that share its words and the ones
//! that share its meaning, ranked together.

use super::{
    MemoryRow,
    vectors::{self, Meaning},
};
use crate::{
    actor::{Host, now},
    model::Models,
};
use anyhow::Result;
use ene_core::memory::{fts_terms, fuse, recall_score};
use ene_rpc as w;
use sqlx::{SqliteConnection, SqlitePool};
use std::time::Duration;

/// Which of the memories a companion can see a question may reach.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// What comes to mind by itself, which leaves out what was forgotten or
    /// corrected.
    Recallable,
    /// Everything that is kept.
    Kept,
}

/// Characters of pinned memory a single recall may carry. Counting characters
/// rather than UTF-8 bytes keeps a Japanese fact from costing three times the
/// budget of the same fact in Latin script.
const PINNED_CHARS: usize = 3000;

/// How many memories a turn recalls beside the pinned ones.
const RECALLED: usize = 8;

/// The most memories either half of a ranking contributes, and the most one
/// search answers with.
pub(super) const HITS: u32 = 100;

/// How long the meaning half of a search may take before the words stand alone.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(8);

/// How many memories one search embeds when the index still lacks them.
const SEARCH_INDEXES: u32 = 32;

/// What comes to `companion`'s mind at `question`: its pinned memories, then the
/// ones that answer it best.
pub(crate) async fn recall(
    db: &SqlitePool,
    companion: &str,
    question: &str,
    meaning: Option<&Meaning>,
) -> Result<Vec<w::Memory>> {
    let mut db = db.acquire().await?;
    let mut recalled = pinned(&mut db, companion).await?;
    let relevant = ranked(&mut db, companion, question, meaning, Reach::Recallable).await?;
    let relevant: Vec<_> = relevant
        .into_iter()
        .filter(|row| recalled.iter().all(|pinned| pinned.id != row.id))
        .take(RECALLED)
        .collect();
    recalled.extend(relevant);
    Ok(recalled.into_iter().map(Into::into).collect())
}

/// Searches everything a companion keeps, forgotten and corrected memories
/// included.
pub(crate) async fn search(host: &Host, request: w::MemoryQuery) -> Result<w::Memories> {
    let companion = request.companion_id.clone();
    let db = host
        .call(async move |actor| {
            actor.companion(&companion).await?;
            Ok(actor.db.clone())
        })
        .await?;
    find(&db, &host.models, &request).await
}

/// What [`search`] answers, once the companion is known to exist.
///
/// The memories are read after the provider has answered, so one that was erased
/// in the meantime is not found.
pub(crate) async fn find(
    db: &SqlitePool,
    models: &Models,
    request: &w::MemoryQuery,
) -> Result<w::Memories> {
    let companion = &request.companion_id;
    let question = request.query.trim();
    let meaning = meaning(db, models, question).await;
    let mut db = db.acquire().await?;
    let mut rows = ranked(&mut db, companion, question, meaning.as_ref(), Reach::Kept).await?;
    rows.truncate(request.limit.clamp(1, HITS) as usize);
    Ok(w::Memories {
        items: rows.into_iter().map(Into::into).collect(),
        ..Default::default()
    })
}

/// The meaning of a question somebody waits for the answer to, which is worth
/// embedding what the index still lacks. `None` leaves the search to the words.
async fn meaning(db: &SqlitePool, models: &Models, question: &str) -> Option<Meaning> {
    let model = vectors::embedding_model(models, db).await?;
    let asked = async {
        let meaning = Meaning::of(db, &model, question).await?;
        vectors::index(db, &model, SEARCH_INDEXES).await?;
        anyhow::Ok(meaning)
    };
    tokio::time::timeout(SEARCH_TIMEOUT, asked)
        .await
        .unwrap_or_else(|late| Err(late.into()))
        .inspect_err(|error| tracing::debug!(%error, "searching memories by their words alone"))
        .ok()
}

/// The memories that answer `question`, best first.
async fn ranked(
    db: &mut SqliteConnection,
    companion: &str,
    question: &str,
    meaning: Option<&Meaning>,
    reach: Reach,
) -> Result<Vec<MemoryRow>> {
    let worded = worded(db, companion, question, reach).await?;
    let meant = match meaning {
        Some(meaning) => meaning.nearest(db, companion, reach).await?,
        None => Vec::new(),
    };
    let now = now();
    let mut ranked: Vec<_> = fuse([worded, meant], |row| row.id.clone())
        .into_iter()
        .map(|(row, relevance)| {
            let score = recall_score(relevance, row.importance, row.last_used, now);
            (row, score)
        })
        .collect();
    ranked.sort_by(|(a, left), (b, right)| right.total_cmp(left).then_with(|| a.id.cmp(&b.id)));
    Ok(ranked.into_iter().map(|(row, _)| row).collect())
}

/// The memories that share words with `question`, closest first. One too short
/// for the index is looked for as it is written.
pub(super) async fn worded(
    db: &mut SqliteConnection,
    companion: &str,
    question: &str,
    reach: Reach,
) -> Result<Vec<MemoryRow>> {
    let question = question.trim();
    let terms = fts_terms(question);
    if !terms.is_empty() {
        let rows: Vec<MemoryRow> = sqlx::query_as(
            "SELECT m.* FROM memory_fts JOIN memories m ON m.rowid=memory_fts.rowid
             WHERE memory_fts MATCH ? AND (m.companion_id=? OR m.shared=1) AND (m.recallable OR ?)
             ORDER BY rank,m.id LIMIT ?",
        )
        .bind(terms.join(" OR "))
        .bind(companion)
        .bind(reach == Reach::Kept)
        .bind(HITS)
        .fetch_all(&mut *db)
        .await?;
        if !rows.is_empty() {
            return Ok(rows);
        }
    }
    Ok(sqlx::query_as(
        "SELECT * FROM memories WHERE instr(lower(text),lower(?))>0
         AND (companion_id=? OR shared=1) AND (recallable OR ?)
         ORDER BY importance DESC,last_used DESC,id LIMIT ?",
    )
    .bind(question)
    .bind(companion)
    .bind(reach == Reach::Kept)
    .bind(HITS)
    .fetch_all(db)
    .await?)
}

/// The memories every prompt carries, newest first while their characters fit.
async fn pinned(db: &mut SqliteConnection, companion: &str) -> Result<Vec<MemoryRow>> {
    let rows: Vec<MemoryRow> = sqlx::query_as(
        "SELECT * FROM memories WHERE (companion_id=? OR shared=1) AND recallable AND importance=10
         ORDER BY max(last_used,updated_at) DESC,id LIMIT 64",
    )
    .bind(companion)
    .fetch_all(db)
    .await?;
    let mut remaining = PINNED_CHARS;
    Ok(rows
        .into_iter()
        .filter(|row| {
            let left = remaining.checked_sub(row.text.chars().count());
            remaining = left.unwrap_or(remaining);
            left.is_some()
        })
        .collect())
}
