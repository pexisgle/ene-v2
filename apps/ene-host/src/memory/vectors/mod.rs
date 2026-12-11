//! Vector recall: one embedding space per provider configuration, the vectors
//! persisted beside the memories they describe, and the ranking explicit search
//! and dialogue recall fuse with their lexical hits.
mod backfill;
pub(crate) use backfill::backfill_once;

use crate::{
    memory::MemoryRow,
    model::{Model, truncate},
    store,
};
use anyhow::Result;
use ene_core::mind::{cosine_le_f32, recall_rank, recall_score};
use ene_rpc::Memory;
use sqlx::SqlitePool;
use std::{collections::HashMap, time::Duration};
use tokio_util::sync::CancellationToken;

/// The text preprocessing generation in a space id. It is bumped whenever the
/// words handed to the model change, so older vectors never get compared.
const PREP: &str = "text-v1";

/// Maximum missing vectors an explicit search computes in one call.
const EMBED_PER_CALL: usize = 32;

/// The most semantic hits one fused ranking takes from the index.
const SEMANTIC_HITS: usize = 64;

/// Candidate memories one ranking considers, newest first.
const CANDIDATES: i64 = 1024;

/// How long the vector half of an explicit search may take before the lexical
/// hits stand alone.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(8);

/// Where a vector belongs: the fingerprint of the configuration that produced
/// it and the width of its space.
struct Space {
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
        let mut options =
            serde_json::from_str::<serde_json::Value>(model.connection.options_json.trim())
                .ok()
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::json!({}));
        // A compatible server's completion API has no say in its vectors, and
        // `openai-compatible` connections were `openai` ones before the two
        // were told apart: neither may orphan the vectors already stored.
        let adapter = match model.connection.adapter.trim() {
            "openai-compatible" => {
                if let Some(options) = options.as_object_mut() {
                    options.remove("api");
                }
                "openai"
            }
            adapter => adapter,
        };
        let mut canonical = serde_json::json!({
            "adapter": adapter,
            "endpoint": model.connection.endpoint.trim_end_matches('/'),
            "model": model.selection.model.trim(),
            "options": options,
            "dimensions": dimensions,
            "preprocessing": PREP,
        });
        if model.connection.adapter == "plugin" {
            canonical["plugin"] =
                serde_json::json!([model.connection.plugin_id, model.connection.provider]);
        }
        Ok(Self {
            id: store::fingerprint(&canonical)?,
            dimensions,
        })
    }
}

/// The embedding space and query vector of `question`.
async fn embedding_of(
    db: &SqlitePool,
    model: &Model,
    question: &str,
    cancel: &CancellationToken,
) -> Result<(Space, Vec<f64>)> {
    let mut vectors = model
        .embed_query(vec![truncate(question, 1500).to_owned()], cancel)
        .await?;
    let query = vectors
        .pop()
        .ok_or_else(|| anyhow::anyhow!("invalid query embedding"))?;
    let space = Space::of(model, query.len())?;
    if model.selection.dimensions == 0 {
        record_dimensions(db, model, space.dimensions).await?;
    }
    Ok((space, query))
}

async fn record_dimensions(db: &SqlitePool, model: &Model, dimensions: usize) -> Result<()> {
    sqlx::query(
        "INSERT INTO embedding_dimensions(config,dimensions) VALUES(?,?)
                 ON CONFLICT(config) DO UPDATE SET dimensions=excluded.dimensions
                 WHERE dimensions<>excluded.dimensions",
    )
    .bind(Space::of(model, 0)?.id)
    .bind(i64::try_from(dimensions)?)
    .execute(db)
    .await?;
    Ok(())
}

/// The memories `companion` may recall, newest first.
async fn candidates(
    db: &SqlitePool,
    companion: &str,
    minimum: u8,
    include_superseded: bool,
    missing_space: Option<&str>,
    limit: i64,
) -> Result<Vec<MemoryRow>> {
    Ok(sqlx::query_as::<_, MemoryRow>(
            "SELECT id,revision,text,importance,last_used,companion_id,shared,provenance,superseded_by
             FROM memories WHERE (companion_id=? OR shared=1) AND importance>=? AND (superseded_by IS NULL OR ?)
             AND NOT EXISTS (SELECT 1 FROM memory_embeddings e
                 WHERE e.space=? AND e.memory_id=memories.id AND e.revision=memories.revision)
             ORDER BY max(last_used,updated_at) DESC,id LIMIT ?",
        )
        .bind(companion)
        .bind(minimum)
        .bind(include_superseded)
        .bind(missing_space)
        .bind(limit)
        .fetch_all(db)
        .await?)
}

/// One comparison of the stored vectors: the space, the query, and the
/// connection that may embed what the index lacks.
struct Vectors<'a> {
    db: &'a SqlitePool,
    model: &'a Model,
    space: &'a Space,
    query: &'a [f64],
    cancel: &'a CancellationToken,
}

impl Vectors<'_> {
    /// Cosine similarity of the query against `rows`, closest first.
    ///
    /// With `backfill_missing`, the memories that have no vector yet are
    /// embedded on the spot, up to the per-search limit. Without it only the
    /// vectors already persisted are scored, so a dialogue turn never waits
    /// for the provider: the background [`backfill_once`] pass indexes the
    /// rest.
    async fn rank(&self, rows: &[MemoryRow], backfill_missing: bool) -> Result<Vec<(usize, f64)>> {
        // A stored vector is compared in place, so ranking allocates nothing
        // per candidate; only the query is converted, once.
        let query32: Vec<f32> = self.query.iter().map(|&value| value as f32).collect();
        let keys: Vec<_> = rows.iter().map(|row| (&row.id, row.revision)).collect();
        let indexed = sqlx::query_as::<_, (i64, Option<Vec<u8>>)>(
            "SELECT j.key, e.vector FROM json_each(?) j
             LEFT JOIN memory_embeddings e ON e.space=? AND e.memory_id=json_extract(j.value,'$[0]')
                 AND e.revision=json_extract(j.value,'$[1]')",
        )
        .bind(serde_json::to_string(&keys)?)
        .bind(&self.space.id)
        .fetch_all(self.db)
        .await?;
        let mut semantic = Vec::new();
        let mut missing = Vec::new();
        for (index, blob) in indexed {
            let index = usize::try_from(index)?;
            if let Some(score) = blob.and_then(|bytes| cosine_le_f32(&query32, &bytes)) {
                semantic.push((index, f64::from(score)));
            } else if backfill_missing && missing.len() < EMBED_PER_CALL {
                missing.push((index, &rows[index]));
            }
        }
        if !missing.is_empty() {
            self.embed_missing(missing, &mut semantic).await?;
        }
        semantic.retain(|(_, score)| score.is_finite());
        semantic.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(semantic)
    }

    /// Embeds the memories the index lacks, persists their vectors and scores
    /// what they yield.
    async fn embed_missing(
        &self,
        missing: Vec<(usize, &MemoryRow)>,
        semantic: &mut Vec<(usize, f64)>,
    ) -> Result<()> {
        let input = missing
            .iter()
            .map(|(_, row)| truncate(&row.text, 1500).to_owned())
            .collect();
        let vectors = self.model.embed(input, self.cancel).await?;
        let mut tx = self.db.begin().await?;
        for ((index, row), vector) in missing.into_iter().zip(vectors) {
            if persist(&mut tx, self.space, row, &vector).await? {
                semantic.push((index, cosine(self.query, &vector)));
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

/// A late embedding must never recreate data for an erased or edited memory.
async fn persist(
    db: &mut sqlx::SqliteConnection,
    space: &Space,
    row: &MemoryRow,
    vector: &[f64],
) -> Result<bool> {
    if vector.len() != space.dimensions {
        return Ok(false);
    }
    Ok(sqlx::query(
        "INSERT INTO memory_embeddings(space,memory_id,revision,vector,updated_at)
             SELECT ?,id,revision,?,unixepoch() FROM memories WHERE id=? AND revision=?
             ON CONFLICT(space,memory_id,revision)
             DO UPDATE SET vector=excluded.vector,updated_at=excluded.updated_at",
    )
    .bind(&space.id)
    .bind(encode_vector(vector))
    .bind(&row.id)
    .bind(row.revision)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

/// Recalls memories for a dialogue turn: pinned facts first, then the
/// lexical and semantic hits fused by [`recall_rank`].
pub(crate) async fn recall(
    db: &SqlitePool,
    model: &Model,
    companion: &str,
    question: &str,
    memories: &[Memory],
    cancel: &CancellationToken,
) -> Result<Vec<Memory>> {
    let (space, query) = embedding_of(db, model, question, cancel).await?;
    let rows = candidates(db, companion, 2, false, None, CANDIDATES).await?;
    let semantics = Vectors {
        db,
        model,
        space: &space,
        query: &query,
        cancel,
    };
    // A turn is answered from the index as it stands: the missing vectors are
    // the background pass's work, not the speaker's.
    let semantic = semantics.rank(&rows, false).await?;
    let lexical_rows = crate::memory::current_rows(db, companion, memories, false).await?;
    let lexical: Vec<_> = lexical_rows.iter().map(|row| &row.id).collect();
    let semantic: Vec<_> = semantic
        .iter()
        .take(SEMANTIC_HITS)
        .map(|(index, _)| &rows[*index].id)
        .collect();
    let mut ranks: HashMap<_, _> = recall_rank([lexical, semantic])
        .into_iter()
        .map(|(key, rank)| (key.clone(), rank))
        .collect();
    let now = crate::actor::now();
    let mut candidates: Vec<_> = lexical_rows
        .into_iter()
        .chain(rows)
        .filter_map(|row| {
            let relevance = ranks.remove(&row.id)?;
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
        let (space, query) = embedding_of(db, model, question, cancel).await?;
        let rows = candidates(db, companion, 0, true, None, CANDIDATES).await?;
        // An explicit search may wait for the vectors it needs: the person
        // asked for them.
        let ranked = Vectors {
            db,
            model,
            space: &space,
            query: &query,
            cancel,
        }
        .rank(&rows, true)
        .await?;
        Ok::<_, anyhow::Error>((rows, ranked))
    };
    let vector = tokio::time::timeout(SEARCH_TIMEOUT, vector)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")));
    let (rows, ranked) = match vector {
        Ok(vector) => vector,
        Err(error) => {
            tracing::debug!(%error, "vector search unavailable; keeping lexical hits");
            return lexical.into_iter().map(Memory::from).collect();
        }
    };
    let lexical_ids: Vec<&String> = lexical.iter().map(|row| &row.id).collect();
    let ranked = ranked.into_iter().take(SEMANTIC_HITS).collect::<Vec<_>>();
    let semantic_ids: Vec<&String> = ranked.iter().map(|(index, _)| &rows[*index].id).collect();
    let ranks: HashMap<String, f64> = recall_rank([lexical_ids, semantic_ids])
        .into_iter()
        .map(|(id, rank)| (id.to_owned(), rank))
        .collect();
    let mut found: HashMap<String, MemoryRow> = lexical
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();
    for (index, _) in &ranked {
        let row = &rows[*index];
        found.entry(row.id.clone()).or_insert_with(|| row.clone());
    }
    let now = crate::actor::now();
    let mut scored: Vec<(MemoryRow, f64)> = found
        .into_values()
        .filter_map(|row| {
            let relevance = *ranks.get(&row.id)?;
            let score = recall_score(relevance, row.importance, row.last_used, now);
            Some((row, score))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.0.importance.cmp(&a.0.importance))
            .then_with(|| a.0.id.cmp(&b.0.id))
    });
    scored.truncate(limit);
    scored.into_iter().map(|(row, _)| row.into()).collect()
}

/// What one explicit search fuses: the lexical hits already found.
pub(crate) struct Hybrid<'a> {
    pub companion: &'a str,
    pub question: &'a str,
    pub lexical: Vec<MemoryRow>,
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
    values
        .iter()
        .flat_map(|&value| (value as f32).to_le_bytes())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{actor::now, model::Models};
    use axum::{Json, Router, routing::post};
    use ene_rpc::{Connection, ModelSelection, model_selection::Role};
    use serde_json::{Value, json};
    use std::sync::Arc;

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

    /// An embeddings endpoint that answers every input alike and records how
    /// many inputs each request carried.
    async fn counted_embeddings(
        batches: Arc<parking_lot::Mutex<Vec<usize>>>,
    ) -> Result<(String, tokio::task::JoinHandle<()>)> {
        let router = Router::new().route(
            "/v1/embeddings",
            post(move |Json(request): Json<Value>| {
                let batches = batches.clone();
                async move {
                    let inputs = request["input"].as_array().cloned().unwrap_or_default();
                    batches.lock().push(inputs.len());
                    let data: Vec<Value> = inputs
                        .iter()
                        .enumerate()
                        .map(|(index, _)| {
                            json!({"object":"embedding","index":index,"embedding":[1.0,0.0,0.0]})
                        })
                        .collect();
                    Json(json!({
                        "object": "list",
                        "data": data,
                        "model": "fixture",
                        "usage": {"prompt_tokens": 1, "total_tokens": 1},
                    }))
                }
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
            endpoint: endpoint.into(),
            kind: ene_rpc::ProviderKind::Model.into(),
            adapter: "openai-compatible".into(),
            enabled: true,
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

    fn row(id: &str) -> MemoryRow {
        MemoryRow {
            id: id.into(),
            companion_id: "ene".into(),
            revision: 1,
            text: "紅茶が好き".into(),
            importance: 6,
            last_used: now(),
            ..Default::default()
        }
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
        // Neither the completion API nor the split of `openai` connections
        // into `openai-compatible` ones changes what a vector means.
        let mut responses = model.clone();
        responses.connection.options_json = r#"{"api":"responses"}"#.into();
        assert_eq!(space, Space::of(&responses, 8)?.id);
        let mut before_split = model.clone();
        before_split.connection.adapter = "openai".into();
        assert_eq!(space, Space::of(&before_split, 8)?.id);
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
        let lexical = vec![row("tea")];
        let hits = search_hybrid(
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
        let lexical = vec![row("tea")];
        let hits = search_hybrid(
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
    async fn a_dialogue_turn_scores_only_the_vectors_the_index_already_holds() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let batches = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (endpoint, fixture) = counted_embeddings(Arc::clone(&batches)).await?;
        let model = embedding_model(&db, state.path(), &endpoint, 3).await?;
        remember(&db, "tea", "紅茶が好き").await?;
        remember(&db, "drinks", "温かい飲み物が好み").await?;
        let hits = recall(&db, &model, "ene", "紅茶", &[], &CancellationToken::new()).await?;
        assert!(hits.is_empty(), "nothing is indexed yet: {hits:?}");
        // The query is embedded once, and not one memory beside it: the
        // background pass indexes those.
        assert_eq!(*batches.lock(), [1], "only the query is embedded");
        fixture.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_late_embedding_cannot_restore_an_erased_or_edited_revision() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        remember(&db, "edited", "original").await?;
        remember(&db, "erased", "original").await?;
        let pending = candidates(&db, "ene", 2, false, None, 10).await?;
        assert_eq!(pending.len(), 2);
        sqlx::query("INSERT INTO memory_embeddings SELECT 'test',id,revision,zeroblob(4),unixepoch() FROM memories").execute(&db).await?;
        sqlx::query("UPDATE memories SET revision=2, text='corrected' WHERE id='edited'")
            .execute(&db)
            .await?;
        sqlx::query("DELETE FROM memories WHERE id='erased'")
            .execute(&db)
            .await?;
        let mut tx = db.begin().await?;
        let space = Space {
            id: "test".into(),
            dimensions: 1,
        };
        for row in pending {
            assert!(!persist(&mut tx, &space, &row, &[1.0]).await?);
        }
        tx.commit().await?;
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM memory_embeddings")
                .fetch_one(&db)
                .await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn backfill_reaches_memories_older_than_the_search_window() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let (endpoint, fixture) = embeddings().await?;
        let model = embedding_model(&db, state.path(), &endpoint, 3).await?;
        remember(&db, "oldest", "original lexical match").await?;
        sqlx::query("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?)
            INSERT INTO memories(id,companion_id,shared,revision,text,importance,provenance,updated_at,last_used)
            SELECT 'new-'||i,'ene',0,1,'tea',6,'test',unixepoch()+10,unixepoch()+10 FROM n")
            .bind(CANDIDATES).execute(&db).await?;
        let cancel = CancellationToken::new();
        let hits = recall(
            &db,
            &model,
            "ene",
            "original lexical match",
            &[memory("oldest")],
            &cancel,
        )
        .await?;
        assert!(hits.iter().any(|m| m.id == "oldest"));
        sqlx::query("INSERT OR REPLACE INTO memory_embeddings SELECT ?,id,revision,zeroblob(12),unixepoch() FROM memories WHERE id<>'oldest'")
            .bind(Space::of(&model, 3)?.id).execute(&db).await?;
        assert_eq!(
            backfill_once(&db, &model, "ene", &CancellationToken::new()).await?,
            1
        );
        fixture.abort();
        Ok(())
    }

    #[tokio::test]
    async fn failed_embedding_provider_does_not_starve_the_next_companion() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let (endpoint, fixture) = embeddings().await?;
        for (id, url) in [("a", format!("{endpoint}/unavailable")), ("b", endpoint)] {
            let mut model = embedding_model(&db, state.path(), &url, 3).await?;
            model.connection.id = id.into();
            model.selection.connection_id = id.into();
            let mut companion = ene_rpc::Companion {
                id: id.into(),
                models: vec![model.selection],
                ..Default::default()
            };
            let mut write = db.begin().await?;
            store::put_setting(&mut write, &mut companion).await?;
            store::put_setting(&mut write, &mut model.connection).await?;
            write.commit().await?;
            remember(&db, id, "tea").await?;
            sqlx::query("UPDATE memories SET companion_id=? WHERE id=?")
                .bind(id)
                .bind(id)
                .execute(&db)
                .await?;
        }
        let cancel = CancellationToken::new();
        let models = Models::new(db.clone(), state.path().to_owned())?;
        crate::memory::backfill_cycle(&models, &db, &cancel).await?;
        let indexed: Vec<String> = sqlx::query_scalar("SELECT memory_id FROM memory_embeddings")
            .fetch_all(&db)
            .await?;
        assert_eq!(indexed, ["b"]);
        fixture.abort();
        Ok(())
    }

    #[tokio::test]
    async fn backfill_embeds_only_the_memories_of_its_space() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let (endpoint, fixture) = embeddings().await?;
        let model = embedding_model(&db, state.path(), &endpoint, 0).await?;
        remember(&db, "tea", "紅茶が好き").await?;
        remember(&db, "drinks", "温かい飲み物が好み").await?;
        let cancel = CancellationToken::new();
        assert_eq!(backfill_once(&db, &model, "ene", &cancel).await?, 2);
        // A pre-upgrade index has vectors but no remembered default width.
        sqlx::query("DELETE FROM embedding_dimensions")
            .execute(&db)
            .await?;
        assert_eq!(
            backfill_once(&db, &model, "ene", &cancel).await?,
            1,
            "one observation of the default width reuses the rest of the old index"
        );
        fixture.abort();
        assert!(fixture.await.is_err());
        assert_eq!(
            backfill_once(&db, &model, "ene", &cancel).await?,
            0,
            "a second cycle has nothing left to embed"
        );
        let stored = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM memory_embeddings")
            .fetch_one(&db)
            .await?;
        assert_eq!(stored, 2);
        Ok(())
    }
}
