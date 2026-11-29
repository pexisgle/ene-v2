//! The background pass that fills the vector index.
//!
//! Recall and search embed what they need eagerly, so a cold index only costs
//! a delay. This cycle embeds what nobody asked for yet, bounded per call so
//! the provider is never saturated by one companion's backlog.

use super::{MAX_DIMENSIONS, Row, Space, Vectors};
use crate::model::{Model, truncate};
use anyhow::{Result, ensure};
use sqlx::SqlitePool;
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;

/// Memories one background cycle embeds, in batches of this size.
const BACKFILL_PER_CYCLE: usize = 256;
const BACKFILL_BATCH: usize = 16;

impl Vectors {
    /// Embeds the memories of this space that have no vector yet, at most
    /// [`BACKFILL_PER_CYCLE`] per call, and reports how many were stored.
    pub(crate) async fn backfill_once(
        &self,
        db: &SqlitePool,
        model: &Model,
        companion: &str,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        let rows = Self::candidates(db, companion, 2, false).await?;
        let Some(first) = rows.first() else {
            return Ok(0);
        };
        // A width the connection pins needs no probe. Otherwise the model's
        // actual answer decides it, and that vector is kept rather than asked
        // for twice.
        let pinned = usize::try_from(model.selection.dimensions).unwrap_or(0);
        let probe = if pinned == 0 {
            let mut probe = model
                .embed(vec![truncate(&first.text, 1500).to_owned()], cancel)
                .await?;
            probe.pop()
        } else {
            None
        };
        let dimensions = probe.as_ref().map_or(pinned, Vec::len).min(MAX_DIMENSIONS);
        if dimensions == 0 {
            return Ok(0);
        }
        let space = Space::of(model, dimensions)?;
        let present: HashSet<(String, i64)> = sqlx::query_as::<_, (String, i64)>(
            "SELECT memory_id, revision FROM memory_embeddings WHERE space=?",
        )
        .bind(&space.id)
        .fetch_all(db)
        .await?
        .into_iter()
        .collect();
        let missing: Vec<&Row> = rows
            .iter()
            .filter(|row| !present.contains(&(row.id.clone(), row.revision)))
            .take(BACKFILL_PER_CYCLE)
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let mut stored = 0;
        let mut pending = missing.as_slice();
        if let Some(vector) = probe
            && pending.first().is_some_and(|row| row.id == first.id)
        {
            stored += self.persist(db, &space, &[(first.clone(), vector)]).await?;
            pending = &pending[1..];
        }
        for batch in pending.chunks(BACKFILL_BATCH) {
            if cancel.is_cancelled() {
                break;
            }
            let input = batch
                .iter()
                .map(|row| truncate(&row.text, 1500).to_owned())
                .collect::<Vec<_>>();
            let vectors = model.embed(input, cancel).await?;
            ensure!(vectors.len() == batch.len(), "embedding batch size changed");
            let pairs = batch
                .iter()
                .zip(vectors)
                .map(|(row, vector)| ((*row).clone(), vector))
                .collect::<Vec<_>>();
            stored += self.persist(db, &space, &pairs).await?;
        }
        Ok(stored)
    }
}
