use crate::{
    model::{Model, truncate},
    store,
};
use anyhow::{Result, ensure};
use ene_core::mind::recall_rank;
use ene_rpc::Memory;
use sqlx::SqlitePool;
use std::{collections::HashMap, sync::Arc};
use tokio_util::sync::CancellationToken;

type Cache = HashMap<(String, String, i64), Arc<[f64]>>;

#[derive(Clone, Default)]
pub(crate) struct Vectors(Arc<parking_lot::Mutex<Cache>>);

impl Vectors {
    pub(crate) fn evict(&self, id: &str) {
        self.0.lock().retain(|(_, key, _), _| key != id);
    }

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
        let query = model
            .embed(vec![truncate(question, 1500).to_owned()], cancel)
            .await?;
        let query = query
            .first()
            .filter(|vector| !vector.is_empty() && vector.len() <= 8192)
            .ok_or_else(|| anyhow::anyhow!("invalid query embedding"))?;
        let dimensions = query.len();
        let space = store::fingerprint(&(
            &model.connection.id,
            &model.connection.endpoint,
            &model.connection.options_json,
            model.connection.revision,
            &model.selection.model,
            dimensions,
            "text-v1",
        ))?;
        let rows = sqlx::query_as::<_, (String, i64, String, u8, i64, String, bool)>(
            "SELECT id, revision, text, importance, last_used, companion_id, shared
             FROM memories WHERE (companion_id=? OR shared=1) AND importance>=2 AND superseded_by IS NULL
             ORDER BY max(last_used,updated_at) DESC,id LIMIT 1024",
        )
        .bind(companion)
        .fetch_all(db)
        .await?;
        let keys: Vec<_> = rows
            .iter()
            .map(|(id, revision, ..)| (space.clone(), id.clone(), *revision))
            .collect();
        // Hydrate in-memory cache from persisted SQLite embeddings for this space.
        let persisted = sqlx::query_as::<_, (String, i64, Vec<u8>)>(
            "SELECT memory_id, revision, vector FROM memory_embeddings WHERE space=?",
        )
        .bind(&space)
        .fetch_all(db)
        .await?;
        {
            let mut cache = self.0.lock();
            for (memory_id, revision, blob) in persisted {
                let key = (space.clone(), memory_id, revision);
                if !cache.contains_key(&key)
                    && let Some(vector) = decode_vector(&blob, dimensions)
                {
                    if cache.len() >= 8192 {
                        cache.clear();
                    }
                    cache.insert(key, vector.into());
                }
            }
        }
        let at_most = 32;
        let miss = {
            let cache = self.0.lock();
            keys.iter()
                .enumerate()
                .filter(|(_, key)| !cache.contains_key(*key))
                .map(|(index, _)| index)
                .take(at_most)
                .collect::<Vec<_>>()
        };
        if !miss.is_empty() {
            let input = miss
                .iter()
                .map(|&index| truncate(&rows[index].2, 1500).to_owned())
                .collect::<Vec<_>>();
            let vectors = model.embed(input, cancel).await?;
            ensure!(vectors.len() == miss.len(), "embedding batch size changed");
            let mut to_store = Vec::new();
            {
                let mut cache = self.0.lock();
                if cache.len() >= 8192 {
                    cache.clear();
                }
                for (index, vector) in miss.into_iter().zip(vectors) {
                    if vector.len() == dimensions && vector.iter().all(|value| value.is_finite()) {
                        to_store.push((
                            keys[index].1.clone(),
                            keys[index].2,
                            encode_vector(&vector),
                        ));
                        cache.insert(keys[index].clone(), vector.into());
                    }
                }
            }
            if !to_store.is_empty() {
                let mut tx = db.begin().await?;
                for (memory_id, revision, blob) in to_store {
                    sqlx::query(
                        "INSERT INTO memory_embeddings(space,memory_id,revision,vector,updated_at)
                         VALUES(?,?,?,?,unixepoch())
                         ON CONFLICT(space,memory_id,revision)
                         DO UPDATE SET vector=excluded.vector,updated_at=excluded.updated_at",
                    )
                    .bind(&space)
                    .bind(memory_id)
                    .bind(revision)
                    .bind(blob)
                    .execute(&mut *tx)
                    .await?;
                }
                tx.commit().await?;
            }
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
        let lexical: Vec<_> = memories.iter().map(|memory| &memory.id).collect();
        let semantic: Vec<_> = semantic
            .iter()
            .take(64)
            .map(|(index, _)| &rows[*index].0)
            .collect();
        let ranks: HashMap<_, _> = recall_rank([lexical, semantic])
            .into_iter()
            .map(|(key, rank)| (key.clone(), rank))
            .collect();
        let mut candidates: Vec<_> = rows
            .into_iter()
            .filter_map(
                |(id, revision, text, importance, last_used, companion_id, shared)| {
                    let relevance = ranks.get(&id)?;
                    let score = ene_core::mind::recall_score(
                        *relevance,
                        importance,
                        last_used,
                        crate::actor::now(),
                    );
                    Some((
                        Memory {
                            id,
                            revision,
                            text,
                            importance: importance.into(),
                            companion_id,
                            shared,
                            ..Default::default()
                        },
                        score,
                    ))
                },
            )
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
}

pub(crate) struct Recall<'a> {
    pub companion: &'a str,
    pub question: &'a str,
    pub memories: &'a [Memory],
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
