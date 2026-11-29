//! Vector recall: one embedding space per provider configuration, the vectors
//! persisted beside the memories they describe, and the ranking explicit search
//! and dialogue recall fuse with their lexical hits.
mod backfill;

use crate::{
    model::{Model, truncate},
    store,
};
use anyhow::{Result, ensure};
use ene_core::mind::{recall_rank, recall_score};
use ene_rpc::Memory;
use sqlx::{FromRow, SqlitePool};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// The text preprocessing generation in a space id. It is bumped whenever the
/// words handed to the model change, so older vectors never get compared.
const PREP: &str = "text-v1";

/// Vectors one call embeds to fill a cold cache, and the most the cache keeps.
const EMBED_PER_CALL: usize = 32;
const CACHE_LIMIT: usize = 8192;

/// The most semantic hits one fused ranking takes from the index.
const SEMANTIC_HITS: usize = 64;

/// Candidate memories one ranking considers, newest first.
const CANDIDATES: i64 = 1024;

/// The widest vector a provider may answer with.
const MAX_DIMENSIONS: usize = 8192;

/// How long the vector half of an explicit search may take before the lexical
/// hits stand alone.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(8);

type Cache = HashMap<(String, String, i64), Arc<[f64]>>;

#[derive(Clone, Default)]
pub(crate) struct Vectors(Arc<parking_lot::Mutex<Cache>>);

/// Where a vector belongs: the fingerprint of the configuration that produced
/// it and the width of its space.
pub(crate) struct Space {
    id: String,
    dimensions: usize,
}

impl Space {
    /// The fingerprint of everything that decides what a stored vector means:
    /// the adapter, the normalized endpoint, the model, its canonical options,
    /// the width, and the preprocessing generation.
    ///
    /// A connection's name and revision are deliberately absent. Renaming a
    /// connection or rotating its credential leaves every part of the meaning
    /// untouched, so persisted vectors survive both.
    fn of(model: &Model, dimensions: usize) -> Result<Self> {
        let options =
            serde_json::from_str::<serde_json::Value>(model.connection.options_json.trim())
                .ok()
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::json!({}));
        let canonical = serde_json::json!({
            "adapter": model.connection.adapter.trim(),
            "endpoint": model.connection.endpoint.trim_end_matches('/'),
            "model": model.selection.model.trim(),
            "options": options,
            "dimensions": dimensions,
            "preprocessing": PREP,
        });
        let fingerprint = store::fingerprint(&canonical)?;
        Ok(Self {
            id: format!(
                "{}@{}:{dimensions}:{PREP}",
                model.selection.model.trim(),
                fingerprint.get(..16).unwrap_or_default()
            ),
            dimensions,
        })
    }
}

/// One stored memory the index may embed and rank.
#[derive(Clone, FromRow)]
struct Row {
    id: String,
    revision: i64,
    text: String,
    importance: u8,
    last_used: i64,
    companion_id: String,
    shared: bool,
    provenance: String,
    superseded_by: Option<String>,
}

impl From<Row> for Memory {
    fn from(row: Row) -> Self {
        Self {
            id: row.id,
            revision: row.revision,
            text: row.text,
            importance: row.importance.into(),
            companion_id: row.companion_id,
            shared: row.shared,
            provenance: row.provenance,
            superseded_by: row.superseded_by.unwrap_or_default(),
            ..Default::default()
        }
    }
}

/// The embedding space and query vector of `question`.
async fn embedding_of(
    model: &Model,
    question: &str,
    cancel: &CancellationToken,
) -> Result<(Space, Vec<f64>)> {
    let mut vectors = model
        .embed(vec![truncate(question, 1500).to_owned()], cancel)
        .await?;
    let query = vectors
        .pop()
        .filter(|vector| !vector.is_empty() && vector.len() <= MAX_DIMENSIONS)
        .ok_or_else(|| anyhow::anyhow!("invalid query embedding"))?;
    let space = Space::of(model, query.len())?;
    Ok((space, query))
}

/// What one semantic comparison scores: the query vector, the space it was
/// embedded in, and the candidate rows to score it against.
struct Comparison<'a> {
    space: &'a Space,
    query: &'a [f64],
    rows: &'a [Row],
}

impl Vectors {
    pub(crate) fn evict(&self, id: &str) {
        self.0.lock().retain(|(_, key, _), _| key != id);
    }

    /// The memories `companion` may recall, newest first.
    async fn candidates(
        db: &SqlitePool,
        companion: &str,
        minimum: u8,
        include_superseded: bool,
    ) -> Result<Vec<Row>> {
        Ok(sqlx::query_as::<_, Row>(
            "SELECT id,revision,text,importance,last_used,companion_id,shared,provenance,superseded_by
             FROM memories WHERE (companion_id=? OR shared=1) AND importance>=? AND (superseded_by IS NULL OR ?)
             ORDER BY max(last_used,updated_at) DESC,id LIMIT ?",
        )
        .bind(companion)
        .bind(minimum)
        .bind(include_superseded)
        .bind(CANDIDATES)
        .fetch_all(db)
        .await?)
    }

    /// Cosine similarity of `query` against `rows`, closest first. Vectors
    /// missing from the cache are embedded and persisted, so a memory revision
    /// costs at most one embedding.
    async fn similarities(
        &self,
        db: &SqlitePool,
        model: &Model,
        comparison: Comparison<'_>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(usize, f64)>> {
        let Comparison { space, query, rows } = comparison;
        let keys: Vec<_> = rows
            .iter()
            .map(|row| (space.id.clone(), row.id.clone(), row.revision))
            .collect();
        // Hydrate the in-memory cache from the persisted vectors of this space.
        let persisted = sqlx::query_as::<_, (String, i64, Vec<u8>)>(
            "SELECT memory_id, revision, vector FROM memory_embeddings WHERE space=?",
        )
        .bind(&space.id)
        .fetch_all(db)
        .await?;
        {
            let mut cache = self.0.lock();
            for (memory_id, revision, blob) in persisted {
                let key = (space.id.clone(), memory_id, revision);
                if !cache.contains_key(&key)
                    && let Some(vector) = decode_vector(&blob, space.dimensions)
                {
                    if cache.len() >= CACHE_LIMIT {
                        cache.clear();
                    }
                    cache.insert(key, vector.into());
                }
            }
        }
        let miss = {
            let cache = self.0.lock();
            keys.iter()
                .enumerate()
                .filter(|(_, key)| !cache.contains_key(*key))
                .map(|(index, _)| index)
                .take(EMBED_PER_CALL)
                .collect::<Vec<_>>()
        };
        if !miss.is_empty() {
            let input = miss
                .iter()
                .map(|&index| truncate(&rows[index].text, 1500).to_owned())
                .collect::<Vec<_>>();
            let vectors = model.embed(input, cancel).await?;
            ensure!(vectors.len() == miss.len(), "embedding batch size changed");
            let pairs = miss
                .into_iter()
                .zip(vectors)
                .map(|(index, vector)| (rows[index].clone(), vector))
                .collect::<Vec<_>>();
            self.persist(db, space, &pairs).await?;
        }
        let mut semantic = {
            let cache = self.0.lock();
            keys.iter()
                .enumerate()
                .filter_map(|(index, key)| {
                    cache.get(key).map(|vector| (index, cosine(query, vector)))
                })
                .filter(|(_, score)| score.is_finite())
                .collect::<Vec<_>>()
        };
        semantic.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(semantic)
    }

    /// Writes `vectors` for `space` and fills the cache with them. A vector of
    /// the wrong width or with a non-finite value is dropped rather than
    /// persisted, so one bad answer cannot poison the space.
    async fn persist(
        &self,
        db: &SqlitePool,
        space: &Space,
        vectors: &[(Row, Vec<f64>)],
    ) -> Result<usize> {
        let mut encoded = Vec::new();
        {
            let mut cache = self.0.lock();
            if cache.len() >= CACHE_LIMIT {
                cache.clear();
            }
            for (row, vector) in vectors {
                if vector.len() != space.dimensions || !vector.iter().all(|value| value.is_finite())
                {
                    continue;
                }
                cache.insert(
                    (space.id.clone(), row.id.clone(), row.revision),
                    vector.as_slice().into(),
                );
                encoded.push((row.id.clone(), row.revision, encode_vector(vector)));
            }
        }
        if encoded.is_empty() {
            return Ok(0);
        }
        let mut tx = db.begin().await?;
        for (memory_id, revision, blob) in &encoded {
            sqlx::query(
                "INSERT INTO memory_embeddings(space,memory_id,revision,vector,updated_at)
                 VALUES(?,?,?,?,unixepoch())
                 ON CONFLICT(space,memory_id,revision)
                 DO UPDATE SET vector=excluded.vector,updated_at=excluded.updated_at",
            )
            .bind(&space.id)
            .bind(memory_id)
            .bind(revision)
            .bind(blob.as_slice())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(encoded.len())
    }

    /// Recalls memories for a dialogue turn: pinned facts first, then the
    /// lexical and semantic hits fused by [`recall_rank`].
    pub(crate) async fn recall(
        &self,
        db: &SqlitePool,
        model: &Model,
        parameters: Recall<'_>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Memory>> {
        let Recall {
            companion,
            question,
            memories,
        } = parameters;
        let (space, query) = embedding_of(model, question, cancel).await?;
        let rows = Self::candidates(db, companion, 2, false).await?;
        let semantic = self
            .similarities(
                db,
                model,
                Comparison {
                    space: &space,
                    query: &query,
                    rows: &rows,
                },
                cancel,
            )
            .await?;
        let lexical: Vec<_> = memories.iter().map(|memory| &memory.id).collect();
        let semantic: Vec<_> = semantic
            .iter()
            .take(SEMANTIC_HITS)
            .map(|(index, _)| &rows[*index].id)
            .collect();
        let ranks: HashMap<_, _> = recall_rank([lexical, semantic])
            .into_iter()
            .map(|(key, rank)| (key.clone(), rank))
            .collect();
        let now = crate::actor::now();
        let mut candidates: Vec<_> = rows
            .into_iter()
            .filter_map(|row| {
                let relevance = *ranks.get(&row.id)?;
                let score = recall_score(relevance, row.importance, row.last_used, now);
                Some((Memory::from(row), score))
            })
            .collect();
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.id.cmp(&b.0.id)));
        let mut output: Vec<_> = memories
            .iter()
            .take_while(|memory| memory.importance == 10)
            .cloned()
            .collect();
        for (memory, _) in candidates {
            if output.len() >= 12 {
                break;
            }
            if !output.iter().any(|saved| saved.id == memory.id) {
                output.push(memory);
            }
        }
        Ok(output)
    }

    /// Fuses the lexical hits of an explicit search with the vector ranking of
    /// the same query. Any failure on the vector side - no answer in time, a
    /// provider error, a changed width - leaves the lexical result untouched,
    /// so an unconfigured or failing provider only loses the semantic half.
    pub(crate) async fn search_hybrid(
        &self,
        db: &SqlitePool,
        model: &Model,
        parameters: Hybrid<'_>,
        cancel: &CancellationToken,
    ) -> Vec<Memory> {
        let Hybrid {
            companion,
            question,
            lexical,
            limit,
        } = parameters;
        let vector = async {
            let (space, query) = embedding_of(model, question, cancel).await?;
            let rows = Self::candidates(db, companion, 0, true).await?;
            let ranked = self
                .similarities(
                    db,
                    model,
                    Comparison {
                        space: &space,
                        query: &query,
                        rows: &rows,
                    },
                    cancel,
                )
                .await?;
            Ok::<_, anyhow::Error>((rows, ranked))
        };
        let (rows, ranked) = match tokio::time::timeout(SEARCH_TIMEOUT, vector).await {
            Ok(Ok(vector)) => vector,
            Ok(Err(error)) => {
                tracing::debug!(%error, "vector search unavailable; keeping lexical hits");
                return lexical.into_iter().map(|(memory, _)| memory).collect();
            }
            Err(_) => {
                tracing::debug!("vector search timed out; keeping lexical hits");
                return lexical.into_iter().map(|(memory, _)| memory).collect();
            }
        };
        let lexical_ids: Vec<&String> = lexical.iter().map(|(memory, _)| &memory.id).collect();
        let ranked = ranked.into_iter().take(SEMANTIC_HITS).collect::<Vec<_>>();
        let semantic_ids: Vec<&String> = ranked.iter().map(|(index, _)| &rows[*index].id).collect();
        let ranks: HashMap<String, f64> = recall_rank([lexical_ids, semantic_ids])
            .into_iter()
            .map(|(id, rank)| (id.to_owned(), rank))
            .collect();
        let mut found: HashMap<String, (Memory, i64)> = lexical
            .into_iter()
            .map(|(memory, last_used)| (memory.id.clone(), (memory, last_used)))
            .collect();
        for (index, _) in &ranked {
            let row = &rows[*index];
            found
                .entry(row.id.clone())
                .or_insert_with(|| (Memory::from(row.clone()), row.last_used));
        }
        let now = crate::actor::now();
        let mut scored: Vec<(Memory, f64)> = found
            .into_values()
            .filter_map(|(memory, last_used)| {
                let relevance = *ranks.get(&memory.id)?;
                let importance = u8::try_from(memory.importance).unwrap_or(u8::MAX);
                Some((memory, recall_score(relevance, importance, last_used, now)))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| b.0.importance.cmp(&a.0.importance))
                .then_with(|| a.0.id.cmp(&b.0.id))
        });
        scored.truncate(limit);
        scored.into_iter().map(|(memory, _)| memory).collect()
    }
}

/// What one dialogue turn recalls.
pub(crate) struct Recall<'a> {
    pub companion: &'a str,
    pub question: &'a str,
    pub memories: &'a [Memory],
}

/// What one explicit search fuses: the lexical hits already found, each with
/// the `last_used` its relevance score decays from.
pub(crate) struct Hybrid<'a> {
    pub companion: &'a str,
    pub question: &'a str,
    pub lexical: Vec<(Memory, i64)>,
    pub limit: usize,
}

fn cosine(query: &[f64], vector: &[f64]) -> f64 {
    let (dot, a, b) = query
        .iter()
        .zip(vector)
        .fold((0.0, 0.0, 0.0), |(dot, a, b), (x, y)| {
            (dot + x * y, a + x * x, b + y * y)
        });
    dot / (a * b).sqrt()
}

fn encode_vector(values: &[f64]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &value in values {
        bytes.extend_from_slice(&(value as f32).to_le_bytes());
    }
    bytes
}

fn decode_vector(bytes: &[u8], expected_dims: usize) -> Option<Vec<f64>> {
    if bytes.len() != expected_dims.checked_mul(4)? {
        return None;
    }
    let mut values = Vec::with_capacity(expected_dims);
    for chunk in bytes.as_chunks::<4>().0 {
        let value = f64::from(f32::from_le_bytes(*chunk));
        if !value.is_finite() {
            return None;
        }
        values.push(value);
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{actor::now, model::Models};
    use axum::{Json, Router, routing::post};
    use ene_rpc::{Connection, ModelSelection, ProviderKind, model_selection::Role};
    use serde_json::{Value, json};

    /// A local OpenAI-compatible embeddings endpoint. Text about tea lands on
    /// one axis and everything else on another, so a paraphrase and the query
    /// share a direction without sharing a single word.
    async fn embeddings() -> Result<(String, tokio::task::JoinHandle<()>)> {
        let router = Router::new().route(
            "/v1/embeddings",
            post(|Json(request): Json<Value>| async move {
                let inputs = request["input"].as_array().cloned().unwrap_or_default();
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(index, input)| {
                        let text = input.as_str().unwrap_or_default();
                        let vector = if text.contains("紅茶") || text.contains("飲み物") {
                            [1.0, 0.0, 0.0]
                        } else {
                            [0.0, 1.0, 0.0]
                        };
                        json!({"object":"embedding","index":index,"embedding":vector})
                    })
                    .collect();
                Json(json!({
                    "object": "list",
                    "data": data,
                    "model": "fixture",
                    "usage": {"prompt_tokens": 1, "total_tokens": 1},
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/v1", listener.local_addr()?);
        let fixture = tokio::spawn(async move {
            let _served = axum::serve(listener, router).await;
        });
        Ok((endpoint, fixture))
    }

    async fn embedding_model(
        db: &SqlitePool,
        state: &std::path::Path,
        endpoint: &str,
        dimensions: u32,
    ) -> Result<Model> {
        let models = Models::new(db.clone(), state.to_owned())?;
        let connection = Connection {
            id: "embedding".into(),
            name: "fixture".into(),
            revision: 1,
            endpoint: endpoint.into(),
            adapter: "fixture".into(),
            enabled: true,
            kind: ProviderKind::OpenaiCompatible.into(),
            ..Default::default()
        };
        let selection = ModelSelection {
            role: Role::Embedding.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
            dimensions,
            ..Default::default()
        };
        models.model(selection, connection).await
    }

    /// Remembers one fact the way `change_memory` does.
    async fn remember(db: &SqlitePool, id: &str, text: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO memories(id,companion_id,shared,revision,text,importance,provenance,updated_at,last_used)
             VALUES(?,'ene',0,1,?,6,'test',unixepoch(),unixepoch())",
        )
        .bind(id)
        .bind(text)
        .execute(db)
        .await?;
        Ok(())
    }

    fn memory(id: &str) -> Memory {
        Memory {
            id: id.into(),
            companion_id: "ene".into(),
            revision: 1,
            text: "紅茶が好き".into(),
            importance: 6,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_renamed_connection_keeps_its_embedding_space() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let model = embedding_model(&db, state.path(), "https://api.example/v1/", 8).await?;
        let space = Space::of(&model, 8)?.id;
        let mut renamed = model.clone();
        renamed.connection.name = "renamed".into();
        renamed.connection.revision = 9;
        assert_eq!(space, Space::of(&renamed, 8)?.id);
        // Anything that changes what a vector means still changes the space.
        let mut moved = model.clone();
        moved.connection.endpoint = "https://other.example/v1".into();
        assert_ne!(space, Space::of(&moved, 8)?.id);
        let mut other = model.clone();
        other.selection.model = "another-model".into();
        assert_ne!(space, Space::of(&other, 8)?.id);
        assert_ne!(space, Space::of(&model, 4)?.id);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_search_fuses_vector_hits_into_the_lexical_ones() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let (endpoint, fixture) = embeddings().await?;
        let model = embedding_model(&db, state.path(), &endpoint, 3).await?;
        remember(&db, "tea", "紅茶が好き").await?;
        remember(&db, "drinks", "温かい飲み物が好み").await?;
        let vectors = Vectors::default();
        let lexical = vec![(memory("tea"), now())];
        let hits = vectors
            .search_hybrid(
                &db,
                &model,
                Hybrid {
                    companion: "ene",
                    question: "紅茶",
                    lexical,
                    limit: 10,
                },
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(
            hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
            ["tea", "drinks"],
            "the paraphrase is found by direction alone"
        );
        // A provider that cannot answer leaves the lexical hits standing.
        let offline = embedding_model(&db, state.path(), "http://127.0.0.1:1", 0).await?;
        let lexical = vec![(memory("tea"), now())];
        let hits = vectors
            .search_hybrid(
                &db,
                &offline,
                Hybrid {
                    companion: "ene",
                    question: "紅茶",
                    lexical,
                    limit: 10,
                },
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "tea");
        fixture.abort();
        Ok(())
    }

    #[tokio::test]
    async fn backfill_embeds_only_the_memories_of_its_space() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let (endpoint, fixture) = embeddings().await?;
        let model = embedding_model(&db, state.path(), &endpoint, 3).await?;
        remember(&db, "tea", "紅茶が好き").await?;
        remember(&db, "drinks", "温かい飲み物が好み").await?;
        let vectors = Vectors::default();
        let cancel = CancellationToken::new();
        assert_eq!(vectors.backfill_once(&db, &model, "ene", &cancel).await?, 2);
        assert_eq!(
            vectors.backfill_once(&db, &model, "ene", &cancel).await?,
            0,
            "a second cycle has nothing left to embed"
        );
        let stored = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM memory_embeddings")
            .fetch_one(&db)
            .await?;
        assert_eq!(stored, 2);
        fixture.abort();
        Ok(())
    }
}
