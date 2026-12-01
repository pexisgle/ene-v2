//! The background pass that fills the vector index.
//!
//! Recall and search embed what they need eagerly, so a cold index only costs
//! a delay. This cycle embeds what nobody asked for yet, bounded per call so
//! the provider is never saturated by one companion's backlog.

use super::{MAX_DIMENSIONS, Space, candidates, embedding_of, persist, record_dimensions};
use crate::model::{Model, truncate};
use anyhow::{Result, ensure};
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
        let input = batch
            .iter()
            .map(|row| truncate(&row.text, 1500).to_owned())
            .collect();
        let vectors = model.embed(input, cancel).await?;
        ensure!(vectors.len() == batch.len(), "embedding batch size changed");
        let dimensions = vectors[0].len();
        ensure!(
            (1..=MAX_DIMENSIONS).contains(&dimensions)
                && vectors.iter().all(|v| v.len() == dimensions),
            "invalid embedding dimensions"
        );
        ensure!(
            pinned == 0 || pinned == dimensions,
            "embedding dimensions changed"
        );
        if space.dimensions != dimensions {
            record_dimensions(db, model, dimensions).await?;
            space = Space::of(model, dimensions)?;
        }
        let mut tx = db.begin().await?;
        for (row, vector) in batch.iter().zip(vectors) {
            stored += usize::from(persist(&mut tx, &space, row, &vector).await?);
        }
        tx.commit().await?;
    }
    Ok(stored)
}
