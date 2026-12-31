//! The namespaced hybrid search index every host plugin shares.
//!
//! One row per document, keyed by its plugin and its own id, holds the text, the
//! plugin's JSON metadata and the document's embedding as packed little-endian
//! `f32` bytes. `plugin_index_fts` indexes the same text with the Japanese
//! unigram/bigram tokenization, and vector search runs over an in-memory cache:
//! SQLite stays the master, the cache is only a copy of it.
//!
//! Both tables are written, deleted and erased inside one transaction, so a
//! history erasure takes every plugin's conversation-class index rows in the
//! same transaction as the core history they came from.

use crate::db::japanese::{tokenize_columns, tokenize_for_query};
use crate::db::{CoreStore, Result, optional_query, placeholders_from, transaction};
use crate::plugin::kv::DATA_CLASS_CONVERSATION;
use ene_domain::id::{CompanionId, PluginId};
use parking_lot::RwLock;
use rusqlite::{Connection, ToSql, params, params_from_iter};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// How many bytes one `f32` embedding value occupies in its BLOB.
const FLOAT_BYTES: usize = 4;

/// How many hits one search returns at most. It is above the `MAX_PAGE` a
/// settings page reads (200), so a caller can ask for one hit more than its page
/// and still tell a full page from the last one.
const MAX_HITS: u32 = 250;

/// The rank constant of reciprocal rank fusion.
const RRF_K: f64 = 60.0;

/// How many candidates each side gathers beyond the page, so filtering still
/// leaves a full page.
const CANDIDATE_SLACK: usize = 4;

/// One document of a plugin's index.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginIndexDoc {
    /// The id the document is stored under inside its plugin.
    pub id: String,
    /// The companion the document belongs to, when it is one companion's.
    pub companion_id: Option<CompanionId>,
    /// `conversation` (erased with the history) or `settings` (kept).
    pub data_class: String,
    /// The text the full-text index covers.
    pub text: String,
    /// The plugin's own JSON for the document, returned as stored.
    pub metadata_json: String,
    /// The embedding of the text, when the document has one.
    pub embedding: Option<Vec<f32>>,
    /// Which embedding space `embedding` belongs to. Vectors of one space are
    /// only ever compared with each other.
    pub embedding_space_id: Option<String>,
}

impl PluginIndexDoc {
    /// A `conversation`-class document with empty metadata and no embedding.
    #[must_use]
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            companion_id: None,
            data_class: DATA_CLASS_CONVERSATION.to_owned(),
            text: text.into(),
            metadata_json: "{}".to_owned(),
            embedding: None,
            embedding_space_id: None,
        }
    }
}

/// One search over a plugin's index.
///
/// A query with text and an embedding is a hybrid search: both sides run and
/// their ranks are fused. One with only one of them is that side alone. One with
/// neither lists the documents the filters allow, newest first.
#[derive(Clone, Debug, Default)]
pub struct PluginIndexQuery {
    /// The full-text query, tokenized here; `None` skips the text side.
    pub text: Option<String>,
    /// The query embedding; `None` skips the vector side.
    pub embedding: Option<Vec<f32>>,
    /// The embedding space of `embedding`, which vector search compares against.
    pub embedding_space_id: Option<String>,
    /// Only documents of this companion, when set.
    pub companion_id: Option<CompanionId>,
    /// Also match the shared (`companion_id IS NULL`) documents alongside
    /// `companion_id`'s own; another companion's documents never match.
    pub include_shared: bool,
    /// Only documents of this data class, when set.
    pub data_class: Option<String>,
    /// How many hits to return, clamped to 1..=250.
    pub limit: u32,
    /// How many documents a plain listing skips, so paging through unchanged
    /// documents never repeats or skips one; a search ranks from the start.
    pub offset: u32,
}

/// One hit of a plugin index search.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginIndexHit {
    /// The document's id inside its plugin.
    pub id: String,
    /// The companion the document belongs to, when it is one companion's.
    pub companion_id: Option<CompanionId>,
    /// `conversation` or `settings`.
    pub data_class: String,
    /// The text the document was indexed with.
    pub text: String,
    /// The plugin's own JSON for the document.
    pub metadata_json: String,
    /// Which embedding space the document's vector belongs to, when it has one.
    pub embedding_space_id: Option<String>,
    /// When the document was last written.
    pub updated_at: String,
    /// The fused score: `1/(60+rank_fts) + 1/(60+rank_vec)` over the sides that
    /// ran, so a document both sides rank high scores above one they do not.
    pub score: f64,
}

/// One cached embedding of one document, with the filters a search applies
/// before it ranks.
#[derive(Clone, Debug)]
struct CachedVector {
    /// The document's id inside its plugin.
    id: String,
    /// The embedding itself.
    vector: Vec<f32>,
    /// The companion the document belongs to, when it is one companion's.
    companion_id: Option<String>,
    /// `conversation` (erased with the history) or `settings` (kept).
    data_class: String,
}

/// The plugin and embedding space a cached list belongs to.
type SpaceKey = (String, String);

/// The embeddings of `plugin_index`, loaded on the first vector search of a
/// plugin and embedding space, and dropped whenever a write could have changed
/// them.
#[derive(Debug, Default)]
pub(crate) struct VectorCache {
    spaces: RwLock<HashMap<SpaceKey, Arc<Vec<CachedVector>>>>,
    /// Counts the changes of the cache, so a load that started before one does
    /// not put its now stale vectors back.
    generation: AtomicU64,
}

impl VectorCache {
    /// The cached vectors of one plugin and space, when they are current.
    fn get(&self, key: &SpaceKey) -> Option<Arc<Vec<CachedVector>>> {
        self.spaces.read().get(key).cloned()
    }

    /// The generation a load starts at.
    fn generation(&self) -> u64 {
        self.generation.load(AtomicOrdering::SeqCst)
    }

    /// Keeps `vectors` for `key`, unless the cache changed since `generation`
    /// was read, and returns them either way.
    fn store(
        &self,
        key: SpaceKey,
        vectors: Vec<CachedVector>,
        generation: u64,
    ) -> Arc<Vec<CachedVector>> {
        let vectors = Arc::new(vectors);
        if self.generation.load(AtomicOrdering::SeqCst) == generation {
            self.spaces.write().insert(key, Arc::clone(&vectors));
        }
        vectors
    }

    /// Drops the cached vectors of one plugin, or every cached vector when the
    /// change reached every plugin.
    pub(crate) fn forget(&self, plugin_id: Option<&PluginId>) {
        let mut spaces = self.spaces.write();
        match plugin_id {
            Some(plugin_id) => spaces.retain(|(plugin, _), _| plugin != plugin_id.as_str()),
            None => spaces.clear(),
        }
        self.generation.fetch_add(1, AtomicOrdering::SeqCst);
    }
}

/// The one document lookup the store answers by id.
const DOCUMENT_BY_ID: &str = "SELECT id, companion_id, data_class, text, metadata_json,
        embedding_blob, embedding_space_id
    FROM plugin_index WHERE plugin_id = ?1 AND id = ?2";

/// The full-text side of a search: the best matching documents of one plugin,
/// filtered by companion and data class when the query asks for it. With
/// `include_shared` the shared (`companion_id IS NULL`) documents match alongside
/// the companion's own.
const TEXT_SEARCH: &str = "SELECT i.id
    FROM plugin_index_fts
    JOIN plugin_index i ON i.plugin_id = plugin_index_fts.plugin_id
        AND i.id = plugin_index_fts.doc_id
    WHERE plugin_index_fts MATCH ?1
      AND plugin_index_fts.plugin_id = ?2
      AND (?3 IS NULL OR i.companion_id = ?3 OR (?4 AND i.companion_id IS NULL))
      AND (?5 IS NULL OR i.data_class = ?5)
    ORDER BY bm25(plugin_index_fts)
    LIMIT ?6";

/// Every column of one hit.
const HIT_COLUMNS: &str = "id, companion_id, data_class, text, metadata_json,
    embedding_space_id, updated_at";

impl CoreStore {
    /// Stores (or replaces) one document of a plugin's index with its tokens and
    /// embedding, and drops the cached vectors of that plugin.
    pub async fn put_plugin_index(
        &self,
        plugin_id: &PluginId,
        doc: &PluginIndexDoc,
        now: &str,
    ) -> Result<()> {
        let plugin = plugin_id.clone();
        let document = doc.clone();
        let now = now.to_owned();
        self.write_tx(move |tx| write_document(tx, &plugin, &document, &now))
            .await?;
        self.vectors().forget(Some(plugin_id));
        Ok(())
    }

    /// The document stored under `id` by `plugin_id`, when present.
    pub async fn get_plugin_index(
        &self,
        plugin_id: &PluginId,
        id: &str,
    ) -> Result<Option<PluginIndexDoc>> {
        let plugin = plugin_id.clone();
        let id = id.to_owned();
        self.read(move |connection| {
            optional_query(
                connection,
                DOCUMENT_BY_ID,
                params![plugin.as_str(), id],
                document_from_row,
            )
        })
        .await
    }

    /// Removes one document of a plugin's index; removing one that is already
    /// gone succeeds.
    pub async fn delete_plugin_index(&self, plugin_id: &PluginId, id: &str) -> Result<()> {
        let plugin = plugin_id.clone();
        let id = id.to_owned();
        self.write_tx(move |tx| {
            let plugin = plugin.as_str();
            delete_index_rows(
                tx,
                "plugin_id = ?1 AND id = ?2",
                &[&plugin as &dyn ToSql, &id],
            )
        })
        .await?;
        self.vectors().forget(Some(plugin_id));
        Ok(())
    }

    /// Erases a plugin's index: its conversation-class rows, or every row when
    /// `include_settings` is set. The cached vectors of the plugin go too.
    pub async fn erase_plugin_index(
        &self,
        plugin_id: &PluginId,
        include_settings: bool,
    ) -> Result<()> {
        let plugin = plugin_id.clone();
        let filter = if include_settings {
            "plugin_id = ?1"
        } else {
            "plugin_id = ?1 AND data_class = 'conversation'"
        };
        self.write_tx(move |tx| {
            let plugin = plugin.as_str();
            delete_index_rows(tx, filter, &[&plugin as &dyn ToSql])
        })
        .await?;
        self.vectors().forget(Some(plugin_id));
        self.flush_erasure().await
    }

    /// Searches one plugin's index, best hit first.
    ///
    /// The text side matches the Japanese unigram/bigram index and the vector side
    /// compares cosine similarity in memory; a query with both fuses the two
    /// rankings with reciprocal rank fusion. A query with no text and no
    /// embedding lists the documents the filters allow, newest first, each
    /// scoring 1.0; so does a blank text, which a settings screen sends as `?q=`
    /// when it means the whole page instead of a search.
    pub async fn search_plugin_index(
        &self,
        plugin_id: &PluginId,
        query: &PluginIndexQuery,
    ) -> Result<Vec<PluginIndexHit>> {
        let limit = query.limit.clamp(1, MAX_HITS) as usize;
        if no_text(query) && query.embedding.is_none() {
            return self.list_plugin_index(plugin_id, query, limit).await;
        }
        let text_hits = self.search_plugin_text(plugin_id, query, limit).await?;
        let vector_hits = self.search_plugin_vectors(plugin_id, query, limit).await?;
        let ranked = fuse(
            &text_hits,
            &vector_hits,
            limit.saturating_mul(CANDIDATE_SLACK),
        );
        if ranked.is_empty() {
            return Ok(Vec::new());
        }
        let plugin = plugin_id.clone();
        let ids: Vec<String> = ranked.iter().map(|(id, _)| id.clone()).collect();
        let filters = query.clone();
        let mut found = self
            .read(move |connection| fetch_documents(connection, &plugin, &ids, &filters))
            .await?;
        let mut hits = Vec::with_capacity(ranked.len().min(limit));
        for (id, score) in ranked {
            if hits.len() == limit {
                break;
            }
            if let Some(mut hit) = found.remove(&id) {
                hit.score = score;
                hits.push(hit);
            }
        }
        Ok(hits)
    }

    /// The ids the full-text side ranks, best first.
    async fn search_plugin_text(
        &self,
        plugin_id: &PluginId,
        query: &PluginIndexQuery,
        limit: usize,
    ) -> Result<Vec<String>> {
        let Some(text) = query.text.as_deref() else {
            return Ok(Vec::new());
        };
        let Some(tokens) = tokenize_for_query(text) else {
            return Ok(Vec::new());
        };
        let plugin = plugin_id.clone();
        let companion = query.companion_id.as_ref().map(|id| id.as_str().to_owned());
        let include_shared = query.include_shared;
        let data_class = query.data_class.clone();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read(move |connection| {
            let mut statement = connection.prepare(TEXT_SEARCH)?;
            let ids = statement
                .query_map(
                    params![
                        tokens,
                        plugin.as_str(),
                        companion,
                        include_shared,
                        data_class,
                        limit
                    ],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids)
        })
        .await
    }

    /// The ids the vector side ranks, best first.
    ///
    /// The companion, `include_shared` and data class filters are applied to the
    /// candidates before they are ranked and truncated, so another companion's
    /// higher-scoring vectors can never crowd this companion's out of the page.
    async fn search_plugin_vectors(
        &self,
        plugin_id: &PluginId,
        query: &PluginIndexQuery,
        limit: usize,
    ) -> Result<Vec<(String, f32)>> {
        let (Some(embedding), Some(space)) = (
            query.embedding.as_deref(),
            query.embedding_space_id.as_deref(),
        ) else {
            return Ok(Vec::new());
        };
        let vectors = self.plugin_vectors(plugin_id, space).await?;
        let mut scored: Vec<(String, f32)> = vectors
            .iter()
            .filter(|cached| allowed(query, cached.companion_id.as_deref(), &cached.data_class))
            .map(|cached| (cached.id.clone(), cosine(embedding, &cached.vector)))
            .filter(|(_, score)| *score > 0.0)
            .collect();
        scored.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| left.0.cmp(&right.0))
        });
        scored.truncate(limit.saturating_mul(CANDIDATE_SLACK));
        Ok(scored)
    }

    /// List mode: the documents the filters allow come straight from
    /// `plugin_index`, newest first and then by id, each scoring 1.0. `offset`
    /// skips the documents a previous page already showed.
    async fn list_plugin_index(
        &self,
        plugin_id: &PluginId,
        query: &PluginIndexQuery,
        limit: usize,
    ) -> Result<Vec<PluginIndexHit>> {
        let plugin = plugin_id.clone();
        let companion = query.companion_id.as_ref().map(|id| id.as_str().to_owned());
        let include_shared = query.include_shared;
        let data_class = query.data_class.clone();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset = i64::from(query.offset);
        self.read(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {HIT_COLUMNS} FROM plugin_index
                 WHERE plugin_id = ?1
                   AND (?2 IS NULL OR companion_id = ?2 OR (?3 AND companion_id IS NULL))
                   AND (?4 IS NULL OR data_class = ?4)
                 ORDER BY updated_at DESC, id ASC
                 LIMIT ?5 OFFSET ?6"
            ))?;
            let hits = statement
                .query_map(
                    params![
                        plugin.as_str(),
                        companion,
                        include_shared,
                        data_class,
                        limit,
                        offset
                    ],
                    hit_from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(hits
                .into_iter()
                .map(|mut hit| {
                    hit.score = 1.0;
                    hit
                })
                .collect())
        })
        .await
    }

    /// The embeddings of one plugin and embedding space, from the cache when it
    /// already holds them.
    async fn plugin_vectors(
        &self,
        plugin_id: &PluginId,
        space: &str,
    ) -> Result<Arc<Vec<CachedVector>>> {
        let key: SpaceKey = (plugin_id.as_str().to_owned(), space.to_owned());
        if let Some(vectors) = self.vectors().get(&key) {
            return Ok(vectors);
        }
        let generation = self.vectors().generation();
        let plugin = plugin_id.clone();
        let space = space.to_owned();
        let loaded = self
            .read(move |connection| load_vectors(connection, &plugin, &space))
            .await?;
        Ok(self.vectors().store(key, loaded, generation))
    }
}

/// Writes one document and its search tokens, replacing whatever the plugin
/// stored under the same id.
fn write_document(
    connection: &Connection,
    plugin_id: &PluginId,
    doc: &PluginIndexDoc,
    now: &str,
) -> Result<()> {
    connection.execute(
        "INSERT INTO plugin_index (plugin_id, id, companion_id, data_class, text,
             metadata_json, embedding_blob, embedding_space_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (plugin_id, id) DO UPDATE SET
           companion_id = excluded.companion_id,
           data_class = excluded.data_class,
           text = excluded.text,
           metadata_json = excluded.metadata_json,
           embedding_blob = excluded.embedding_blob,
           embedding_space_id = excluded.embedding_space_id,
           updated_at = excluded.updated_at",
        params![
            plugin_id.as_str(),
            doc.id,
            doc.companion_id.as_ref().map(CompanionId::as_str),
            doc.data_class,
            doc.text,
            doc.metadata_json,
            doc.embedding.as_deref().map(encode_vector),
            doc.embedding_space_id,
            now,
        ],
    )?;
    let tokens = tokenize_columns(&doc.text);
    connection.execute(
        "DELETE FROM plugin_index_fts WHERE plugin_id = ?1 AND doc_id = ?2",
        params![plugin_id.as_str(), doc.id],
    )?;
    connection.execute(
        "INSERT INTO plugin_index_fts (plugin_id, doc_id, unigrams, bigrams) VALUES (?1, ?2, ?3, ?4)",
        params![plugin_id.as_str(), doc.id, tokens.unigrams, tokens.bigrams],
    )?;
    Ok(())
}

/// Deletes the index rows one filter names from the search table and then from
/// the documents, so the search rows leave while the documents still name them.
fn delete_index_rows(connection: &Connection, filter: &str, values: &[&dyn ToSql]) -> Result<()> {
    connection.execute(
        &format!(
            "DELETE FROM plugin_index_fts WHERE (plugin_id, doc_id) IN
             (SELECT plugin_id, id FROM plugin_index WHERE {filter})"
        ),
        values,
    )?;
    connection.execute(&format!("DELETE FROM plugin_index WHERE {filter}"), values)?;
    Ok(())
}

/// Erases the conversation-class rows of every plugin, or of one companion,
/// inside the caller's transaction.
pub(crate) fn erase_conversation_rows(
    connection: &Connection,
    companion_id: Option<&CompanionId>,
) -> Result<()> {
    match companion_id {
        Some(id) => {
            let companion = id.as_str();
            delete_index_rows(
                connection,
                "data_class = 'conversation' AND companion_id = ?1",
                &[&companion as &dyn ToSql],
            )
        }
        None => delete_index_rows(connection, "data_class = 'conversation'", &[]),
    }
}

/// Rebuilds `plugin_index_fts` from `plugin_index` when row counts diverge (for
/// example after a tokenizer migration recreated the FTS table).
pub(crate) fn rebuild_plugin_index_if_needed(connection: &mut Connection) -> Result<()> {
    let docs = crate::db::row_count(connection, "plugin_index")?;
    let indexed = crate::db::row_count(connection, "plugin_index_fts")?;
    if docs == indexed {
        return Ok(());
    }
    tracing::info!(docs, indexed, "rebuilding the plugin search index");
    let stored = {
        let mut statement = connection.prepare("SELECT plugin_id, id, text FROM plugin_index")?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    transaction(connection, |tx| {
        tx.execute("DELETE FROM plugin_index_fts", [])?;
        for (plugin_id, doc_id, text) in &stored {
            let tokens = tokenize_columns(text);
            tx.execute(
                "INSERT INTO plugin_index_fts (plugin_id, doc_id, unigrams, bigrams)
                 VALUES (?1, ?2, ?3, ?4)",
                params![plugin_id, doc_id, tokens.unigrams, tokens.bigrams],
            )?;
        }
        Ok(())
    })
}

/// Loads every embedding of one plugin and embedding space, with the companion
/// and data class each belongs to, so a search filters them before ranking.
fn load_vectors(
    connection: &Connection,
    plugin_id: &PluginId,
    space: &str,
) -> Result<Vec<CachedVector>> {
    let mut statement = connection.prepare(
        "SELECT id, embedding_blob, companion_id, data_class FROM plugin_index
         WHERE plugin_id = ?1 AND embedding_space_id = ?2 AND embedding_blob IS NOT NULL",
    )?;
    let vectors = statement
        .query_map(params![plugin_id.as_str(), space], |row| {
            let blob: Vec<u8> = row.get("embedding_blob")?;
            Ok(CachedVector {
                id: row.get("id")?,
                vector: decode_vector(&blob),
                companion_id: row.get("companion_id")?,
                data_class: row.get("data_class")?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(vectors)
}

/// The documents of `ids`, filtered by the companion and data class the query
/// asks for.
fn fetch_documents(
    connection: &Connection,
    plugin_id: &PluginId,
    ids: &[String],
    query: &PluginIndexQuery,
) -> Result<HashMap<String, PluginIndexHit>> {
    let sql = format!(
        "SELECT {HIT_COLUMNS} FROM plugin_index WHERE plugin_id = ?1 AND id IN ({})",
        placeholders_from(2, ids.len())
    );
    let plugin = plugin_id.as_str();
    let mut values: Vec<&dyn ToSql> = Vec::with_capacity(ids.len() + 1);
    values.push(&plugin);
    values.extend(ids.iter().map(|id| id as &dyn ToSql));
    let mut statement = connection.prepare(&sql)?;
    let rows = statement
        .query_map(params_from_iter(values), hit_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut documents = HashMap::with_capacity(rows.len());
    for hit in rows {
        if allowed(
            query,
            hit.companion_id.as_ref().map(CompanionId::as_str),
            &hit.data_class,
        ) {
            documents.insert(hit.id.clone(), hit);
        }
    }
    Ok(documents)
}

/// Whether one document, by its companion and data class, passes the filters a
/// query asks for. A companion filter keeps that companion's own documents and,
/// with `include_shared`, the shared ones: another companion's document never
/// matches.
fn allowed(query: &PluginIndexQuery, companion_id: Option<&str>, data_class: &str) -> bool {
    if let Some(companion) = query.companion_id.as_ref().map(CompanionId::as_str) {
        let own = companion_id == Some(companion);
        let shared = query.include_shared && companion_id.is_none();
        if !own && !shared {
            return false;
        }
    }
    match query.data_class.as_deref() {
        Some(wanted) => data_class == wanted,
        None => true,
    }
}

/// Whether a query names no text at all: absent, empty or only whitespace.
///
/// A settings screen sends `?q=` with nothing after it, and that means the whole
/// page, never a search for nothing.
fn no_text(query: &PluginIndexQuery) -> bool {
    query
        .text
        .as_deref()
        .is_none_or(|text| text.trim().is_empty())
}

/// One stored document as it was written.
fn document_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginIndexDoc> {
    let blob: Option<Vec<u8>> = row.get("embedding_blob")?;
    Ok(PluginIndexDoc {
        id: row.get("id")?,
        companion_id: row
            .get::<_, Option<String>>("companion_id")?
            .map(CompanionId::from),
        data_class: row.get("data_class")?,
        text: row.get("text")?,
        metadata_json: row.get("metadata_json")?,
        embedding: blob.as_deref().map(decode_vector),
        embedding_space_id: row.get("embedding_space_id")?,
    })
}

/// One hit of a stored document, before its score is known.
fn hit_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PluginIndexHit> {
    Ok(PluginIndexHit {
        id: row.get("id")?,
        companion_id: row
            .get::<_, Option<String>>("companion_id")?
            .map(CompanionId::from),
        data_class: row.get("data_class")?,
        text: row.get("text")?,
        metadata_json: row.get("metadata_json")?,
        embedding_space_id: row.get("embedding_space_id")?,
        updated_at: row.get("updated_at")?,
        score: 0.0,
    })
}

/// Fuses the two rankings with reciprocal rank fusion and returns at most
/// `limit` ids, best first.
fn fuse(text_hits: &[String], vector_hits: &[(String, f32)], limit: usize) -> Vec<(String, f64)> {
    let mut scores: HashMap<&str, f64> = HashMap::new();
    for (rank, id) in text_hits.iter().enumerate() {
        *scores.entry(id.as_str()).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
    }
    for (rank, (id, _)) in vector_hits.iter().enumerate() {
        *scores.entry(id.as_str()).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
    }
    let mut fused: Vec<(&str, f64)> = scores.into_iter().collect();
    fused.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.0.cmp(right.0))
    });
    fused.truncate(limit);
    fused
        .into_iter()
        .map(|(id, score)| (id.to_owned(), score))
        .collect()
}

/// The cosine similarity of two embeddings, zero when they cannot be compared.
fn cosine(left: &[f32], right: &[f32]) -> f32 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let dot: f32 = left
        .iter()
        .zip(right)
        .map(|(left, right)| left * right)
        .sum();
    let scale = left.iter().map(|value| value * value).sum::<f32>().sqrt()
        * right.iter().map(|value| value * value).sum::<f32>().sqrt();
    if scale == 0.0 { 0.0 } else { dot / scale }
}

/// Packs an embedding into the little-endian `f32` bytes a BLOB holds.
fn encode_vector(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// Reads back an embedding [`encode_vector`] packed.
fn decode_vector(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<FLOAT_BYTES>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}
