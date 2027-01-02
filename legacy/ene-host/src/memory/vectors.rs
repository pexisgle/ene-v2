//! The meaning half of recall: what each memory says as a vector, kept beside
//! the memory, and how close a question comes to them.

use super::{
    MemoryRow,
    recall::{HITS, Reach},
};
use crate::{
    model::{Model, Models},
    store,
};
use anyhow::{Context as _, Result};
use ene_core::{memory::cosine_le_f32, text::truncate};
use ene_rpc::model_selection::Role;
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The generation of the text handed to the model, part of every space. Raise it
/// when that text changes, so an older vector is never compared with a new one.
const PREPARATION: &str = "text-v1";

/// The most characters of one text an embedding model is given.
const TEXT_CHARS: usize = 1500;

/// How many indexed memories one question is compared with, newest first.
const COMPARED: u32 = 1024;

/// How often the host indexes the memories no search has asked for yet.
const BACKFILL_INTERVAL: Duration = Duration::from_secs(30);

/// How many of them it embeds at a time, so a backlog never keeps a provider busy.
const BACKFILL: u32 = 256;

/// How many texts one request embeds.
const BATCH: usize = 16;

/// What a question means to one embedding model.
pub(crate) struct Meaning {
    space: String,
    vector: Vec<f32>,
}

/// A memory with the vector that stands for it.
#[derive(FromRow)]
struct Indexed {
    #[sqlx(flatten)]
    row: MemoryRow,
    vector: Vec<u8>,
}

impl Meaning {
    /// Asks `model` what `question` means.
    pub(crate) async fn of(db: &SqlitePool, model: &Model, question: &str) -> Result<Self> {
        let space = space(model)?;
        let vector: Vec<f32> = model
            .embed_query(vec![truncate(question, TEXT_CHARS).to_owned()])
            .await?
            .pop()
            .context("the question has no embedding")?
            .into_iter()
            .map(|value| value as f32)
            .collect();
        // Nothing compares with a vector of another width, which is what a
        // provider leaves behind when it changes the width it answers with.
        sqlx::query("DELETE FROM memory_embeddings WHERE space=? AND length(vector)<>?")
            .bind(&space)
            .bind(i64::try_from(size_of_val(vector.as_slice()))?)
            .execute(db)
            .await?;
        Ok(Self { space, vector })
    }

    /// The indexed memories closest to the question, closest first. A memory
    /// without a vector is left out, so nothing here waits for a provider.
    pub(super) async fn nearest(
        &self,
        db: &mut SqliteConnection,
        companion: &str,
        reach: Reach,
    ) -> Result<Vec<MemoryRow>> {
        let indexed: Vec<Indexed> = sqlx::query_as(
            "SELECT m.*,e.vector FROM memories m JOIN memory_embeddings e ON e.memory_id=m.id
             WHERE e.space=? AND (m.companion_id=? OR m.shared=1) AND (m.recallable OR ?)
             ORDER BY max(m.last_used,m.updated_at) DESC,m.id LIMIT ?",
        )
        .bind(&self.space)
        .bind(companion)
        .bind(reach == Reach::Kept)
        .bind(COMPARED)
        .fetch_all(db)
        .await?;
        let mut near: Vec<(MemoryRow, f32)> = indexed
            .into_iter()
            .filter_map(|Indexed { row, vector }| {
                Some((row, cosine_le_f32(&self.vector, &vector)?))
            })
            .collect();
        near.sort_by(|(_, left), (_, right)| right.total_cmp(left));
        near.truncate(HITS as usize);
        Ok(near.into_iter().map(|(row, _)| row).collect())
    }
}

/// The space a model's vectors belong to: a fingerprint of everything that
/// decides what they mean.
///
/// The connection's name, revision and provider settings are deliberately
/// absent: renaming it, rotating its credential or choosing another API leaves
/// the meaning untouched, so the vectors stay.
fn space(model: &Model) -> Result<String> {
    let provider = &model.provider;
    store::fingerprint(&serde_json::json!({
        "adapter": provider.adapter,
        "endpoint": provider.endpoint().trim_end_matches('/'),
        "plugin": provider.plugin(),
        "model": model.selection.model.trim(),
        "dimensions": model.settings.dimensions,
        "preparation": PREPARATION,
    }))
}

/// Embeds the memories that have no vector yet, newest first and at most `limit`
/// of them. Every memory that is kept has one, whoever may recall it.
pub(super) async fn index(db: &SqlitePool, model: &Model, limit: u32) -> Result<()> {
    let space = space(model)?;
    let rows: Vec<MemoryRow> = sqlx::query_as(
        "SELECT * FROM memories m WHERE NOT EXISTS
         (SELECT 1 FROM memory_embeddings e WHERE e.space=? AND e.memory_id=m.id)
         ORDER BY max(last_used,updated_at) DESC,id LIMIT ?",
    )
    .bind(&space)
    .bind(limit)
    .fetch_all(db)
    .await?;
    for batch in rows.chunks(BATCH) {
        let embedded = embed(model, batch).await?;
        let mut tx = db.begin().await?;
        for (memory, vector) in embedded {
            // A vector that comes after its memory was erased is not kept.
            sqlx::query(
                "INSERT INTO memory_embeddings(space,memory_id,vector)
                 SELECT ?,id,? FROM memories WHERE id=?
                 ON CONFLICT(space,memory_id) DO UPDATE SET vector=excluded.vector",
            )
            .bind(&space)
            .bind(stored(&vector))
            .bind(memory)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// The vectors of `rows`, by the id of their memory. A batch the provider refuses
/// is asked for one by one, so a memory it cannot take holds back no other; it is
/// an error only when it takes none.
async fn embed<'a>(model: &Model, rows: &'a [MemoryRow]) -> Result<Vec<(&'a str, Vec<f64>)>> {
    let text = |row: &MemoryRow| truncate(&row.text, TEXT_CHARS).to_owned();
    if let Ok(vectors) = model.embed(rows.iter().map(text).collect()).await {
        return Ok(rows
            .iter()
            .map(|row| row.id.as_str())
            .zip(vectors)
            .collect());
    }
    let mut embedded = Vec::new();
    let mut failure = None;
    for row in rows {
        match model.embed(vec![text(row)]).await {
            Ok(vectors) => embedded.extend(vectors.into_iter().map(|vector| (&*row.id, vector))),
            Err(error) => {
                tracing::warn!(memory = %row.id, %error, "a memory could not be embedded");
                failure = Some(error);
            }
        }
    }
    match failure {
        Some(error) if embedded.is_empty() => Err(error),
        _ => Ok(embedded),
    }
}

/// A vector as the index keeps it, which is what [`cosine_le_f32`] reads.
fn stored(vector: &[f64]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|&value| (value as f32).to_le_bytes())
        .collect()
}

/// The embedding model of the memories, when the host assigns one. `None` leaves
/// recall and search to the words.
pub(super) async fn embedding_model(models: &Models, db: &SqlitePool) -> Option<Model> {
    let mut read = db.acquire().await.ok()?;
    let assignment = models
        .assigned(&mut read, None, Role::Embedding)
        .await
        .ok()?;
    drop(read);
    assignment.open().await.ok()
}

/// Keeps the index filled until the host stops.
pub(crate) async fn backfill(models: Models, db: SqlitePool, shutdown: CancellationToken) {
    let mut timer = tokio::time::interval(BACKFILL_INTERVAL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let filling = async {
        loop {
            timer.tick().await;
            if let Err(error) = fill(&models, &db).await {
                tracing::debug!(%error, "the memories were not indexed");
            }
        }
    };
    shutdown.run_until_cancelled(filling).await;
}

/// Indexes what the host's embedding model has not seen yet.
pub(super) async fn fill(models: &Models, db: &SqlitePool) -> Result<()> {
    match embedding_model(models, db).await {
        Some(model) => index(db, &model, BACKFILL).await,
        None => Ok(()),
    }
}
