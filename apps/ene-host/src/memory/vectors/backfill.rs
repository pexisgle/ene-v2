//! The background pass that fills the vector index.
//!
//! Recall and search embed what they need eagerly, so a cold index only costs
//! a delay. This cycle embeds what nobody asked for yet, bounded per call so
//! the provider is never saturated by one companion's backlog.

use super::{Space, candidates, embedding_of, persist, record_dimensions};
use crate::{
    memory::MemoryRow,
    model::{Model, truncate},
};
use anyhow::Result;
use sqlx::SqlitePool;
use tokio_util::sync::CancellationToken;

/// Memories one background cycle embeds, in batches of this size.
const BACKFILL_PER_CYCLE: i64 = 256;
const BACKFILL_BATCH: usize = 16;

/// Embeds the memories of this space that have no vector yet, at most
/// [`BACKFILL_PER_CYCLE`] per call, and reports how many were stored.
pub(crate) async fn backfill_once(
    db: &SqlitePool,
    model: &Model,
    companion: &str,
    cancel: &CancellationToken,
) -> Result<usize> {
    let pinned = model.selection.dimensions as usize;
    let mut stored = 0;
    let mut space = if pinned != 0 {
        Space::of(model, pinned)?
    } else if let Some(width) =
        sqlx::query_scalar::<_, u32>("SELECT dimensions FROM embedding_dimensions WHERE config=?")
            .bind(Space::of(model, 0)?.id)
            .fetch_optional(db)
            .await?
    {
        Space::of(model, width as usize)?
    } else {
        // A pre-upgrade index can contain pinned widths that differ from the provider default.
        // Learn that default once, then exclude every existing vector in that space.
        let Some(first) = candidates(db, companion, 2, false, None, 1).await?.pop() else {
            return Ok(0);
        };
        let (space, vector) = embedding_of(db, model, &first.text, cancel).await?;
        let mut conn = db.acquire().await?;
        stored = usize::from(persist(&mut conn, &space, &first, &vector).await?);
        space
    };
    let rows = candidates(
        db,
        companion,
        2,
        false,
        Some(&space.id),
        BACKFILL_PER_CYCLE - i64::try_from(stored)?,
    )
    .await?;
    for batch in rows.chunks(BACKFILL_BATCH) {
        if cancel.is_cancelled() {
            break;
        }
        let embedded = embed_isolated(model, batch, cancel).await?;
        let Some(dimensions) = embedded.first().map(|(_, vector)| vector.len()) else {
            continue;
        };
        if space.dimensions != dimensions {
            record_dimensions(db, model, dimensions).await?;
            space = Space::of(model, dimensions)?;
        }
        let mut tx = db.begin().await?;
        for (index, vector) in embedded {
            stored += usize::from(persist(&mut tx, &space, &batch[index], &vector).await?);
        }
        tx.commit().await?;
    }
    Ok(stored)
}

/// Embeds one batch, isolating any memory the provider rejects.
///
/// A single memory a provider refuses must not keep every memory queued behind
/// it unembedded forever, so a failed batch is retried one memory at a time.
/// The offenders stay without a vector and are tried again next cycle.
async fn embed_isolated(
    model: &Model,
    rows: &[MemoryRow],
    cancel: &CancellationToken,
) -> Result<Vec<(usize, Vec<f64>)>> {
    let input = rows
        .iter()
        .map(|row| truncate(&row.text, 1500).to_owned())
        .collect();
    match model.embed(input, cancel).await {
        Ok(vectors) if vectors.len() == rows.len() => Ok(vectors.into_iter().enumerate().collect()),
        Ok(_) | Err(_) => embed_each(model, rows, cancel).await,
    }
}

async fn embed_one(model: &Model, row: &MemoryRow, cancel: &CancellationToken) -> Result<Vec<f64>> {
    let input = vec![truncate(&row.text, 1500).to_owned()];
    let vectors = model.embed(input, cancel).await?;
    anyhow::ensure!(vectors.len() == 1, "provider returned no embedding");
    vectors
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("provider returned no embedding"))
}

/// Retries a rejected batch one memory at a time. Returns what succeeded, and
/// an error only when nothing did, so an outage still surfaces.
async fn embed_each(
    model: &Model,
    rows: &[MemoryRow],
    cancel: &CancellationToken,
) -> Result<Vec<(usize, Vec<f64>)>> {
    let mut embedded = Vec::new();
    let mut failure = None;
    for (index, row) in rows.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        match embed_one(model, row, cancel).await {
            Ok(vector) => embedded.push((index, vector)),
            Err(error) => {
                tracing::warn!(memory = %row.id, %error, "memory could not be embedded");
                let _ = failure.get_or_insert(error);
            }
        }
    }
    match failure {
        Some(error) if embedded.is_empty() => Err(error),
        _ => Ok(embedded),
    }
}
