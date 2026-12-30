//! The namespaced hybrid search index every host plugin shares.
//!
//! One row per document, keyed by its plugin and its own id, holds the text,
//! the plugin's JSON metadata and the document's embedding as packed
//! little-endian `f32` bytes. `plugin_index_fts` indexes the same text with the
//! Japanese unigram/bigram tokenization, and vector search runs over an
//! in-memory cache: SQLite stays the master, the cache is only a copy of it.
//!
//! Both tables are written, deleted and erased inside one transaction, so a
//! history erasure takes every plugin's conversation-class index rows in the
//! same `BEGIN IMMEDIATE ... COMMIT` as the core history they came from.

use crate::db::{CoreStore, Result, optional_query, placeholders_from};
use crate::japanese::{tokenize_columns, tokenize_for_query};
use crate::plugin_kv::DATA_CLASS_CONVERSATION;
use ene_domain::id::{CompanionId, PluginId};
use parking_lot::RwLock;
use rusqlite::{Connection, TransactionBehavior, params, params_from_iter};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::mem::size_of_val;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// How many bytes one `f32` embedding value occupies in its BLOB.
const FLOAT_BYTES: usize = 4;

/// How many hits one search returns at most. It is above the `MAX_PAGE` a
/// settings page reads (200), so a caller can ask for one hit more than its page
/// and still tell a full page from the last one.
const MAX_HITS: u32 = 250;

/// The rank constant of reciprocal rank fusion. It is large enough that a
/// document both sides rank high stays above one only a single side found.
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

    /// The same document with `embedding` of `space`, as a plugin stores it
    /// after it embedded the text.
    #[must_use]
    pub fn with_embedding(mut self, embedding: Vec<f32>, space: impl Into<String>) -> Self {
        self.embedding = Some(embedding);
        self.embedding_space_id = Some(space.into());
        self
    }

    /// The same document, belonging to `companion_id`.
    #[must_use]
    pub fn of_companion(mut self, companion_id: &CompanionId) -> Self {
        self.companion_id = Some(companion_id.clone());
        self
    }

    /// The same document, kept as a setting across an erasure.
    #[must_use]
    pub fn as_setting(mut self) -> Self {
        self.data_class = crate::plugin_kv::DATA_CLASS_SETTINGS.to_owned();
        self
    }
}

/// One search over a plugin's index.
///
/// A query with text and an embedding is a hybrid search: both sides run and
/// their ranks are fused. One with only one of them is that side alone. One
/// with neither lists the documents the filters allow, newest first.
#[derive(Clone, Debug, Default)]
pub struct PluginIndexQuery {
    /// The full-text query, tokenized here; `None` skips the text side.
    pub text: Option<String>,
    /// The query embedding; `None` skips the vector side.
    pub embedding: Option<Vec<f32>>,
    /// The embedding space of `embedding`, which vector search compares
    /// against.
    pub embedding_space_id: Option<String>,
    /// Only documents of this companion, when set; `None` applies no
    /// companion filter.
    pub companion_id: Option<CompanionId>,
    /// Also match the shared (`companion_id IS NULL`) documents alongside
    /// `companion_id`'s own; another companion's documents never match.
    pub include_shared: bool,
    /// Only documents of this data class, when set.
    pub data_class: Option<String>,
    /// How many hits to return, clamped to 1..=250; 0 reads as 1.
    pub limit: u32,
    /// How many documents of a plain listing to skip. It is honoured when the
    /// query has neither text nor embedding, so paging through unchanged
    /// documents never repeats or skips one; a search ranks from the start.
    pub offset: u32,
}

impl PluginIndexQuery {
    /// A query with every filter open, returning at most `limit` hits.
    #[must_use]
    pub fn new(limit: u32) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// A full-text query for `text`.
    #[must_use]
    pub fn full_text(text: impl Into<String>, limit: u32) -> Self {
        Self {
            text: Some(text.into()),
            ..Self::new(limit)
        }
    }

    /// A vector query for `embedding` in `space`.
    #[must_use]
    pub fn vector(embedding: Vec<f32>, space: impl Into<String>, limit: u32) -> Self {
        Self {
            embedding: Some(embedding),
            embedding_space_id: Some(space.into()),
            ..Self::new(limit)
        }
    }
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

/// One cached embedding of one document.
#[derive(Clone, Debug)]
pub(crate) struct CachedVector {
    /// The document's id inside its plugin.
    pub(crate) id: String,
    /// The embedding itself.
    pub(crate) vector: Vec<f32>,
    /// The companion the document belongs to, when it is one companion's.
    pub(crate) companion_id: Option<String>,
    /// `conversation` (erased with the history) or `settings` (kept).
    pub(crate) data_class: String,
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
    /// The cached vectors of `key`, when they are loaded and current.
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

    /// Drops every space of one plugin.
    fn forget_plugin(&self, plugin_id: &PluginId) {
        self.spaces
            .write()
            .retain(|(plugin, _), _| plugin != plugin_id.as_str());
        self.generation.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// Drops every cached vector, for a change that reached every plugin.
    pub(crate) fn clear(&self) {
        self.spaces.write().clear();
        self.generation.fetch_add(1, AtomicOrdering::SeqCst);
    }
}

impl CoreStore {
    /// Stores (or replaces) one document of a plugin's index with its tokens
    /// and embedding, and drops the cached vectors of that plugin.
    pub async fn put_plugin_index(
        &self,
        plugin_id: &PluginId,
        doc: &PluginIndexDoc,
        now: &str,
    ) -> Result<()> {
        let plugin = plugin_id.clone();
        let document = doc.clone();
        let now = now.to_owned();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            write_document(&tx, &plugin, &document, &now)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.vectors().forget_plugin(plugin_id);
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
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            delete_document(&tx, &plugin, &id)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.vectors().forget_plugin(plugin_id);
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
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            erase_plugin_rows(&tx, &plugin, include_settings)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.vectors().forget_plugin(plugin_id);
        Ok(())
    }

    /// Searches one plugin's index, newest scoring hit first.
    ///
    /// The text side matches the Japanese unigram/bigram index and the vector
    /// side compares cosine similarity in memory; a query with both fuses the
    /// two rankings with reciprocal rank fusion. A query with no text and no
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
        // The filters already ran, so the slack only leaves `fuse` room to rank
        // documents the text side found as well.
        scored.truncate(limit.saturating_mul(CANDIDATE_SLACK));
        Ok(scored)
    }

    /// List mode: no search side ran, so the documents the filters allow come
    /// straight from `plugin_index`, newest first and then by id, each scoring
    /// 1.0. `offset` skips the documents a previous page already showed.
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
            let mut statement = connection.prepare(LIST_SEARCH)?;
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

/// The one document lookup the store answers by id.
const DOCUMENT_BY_ID: &str = "SELECT id, companion_id, data_class, text, metadata_json,
        embedding_blob, embedding_space_id
    FROM plugin_index WHERE plugin_id = ?1 AND id = ?2";

/// The full-text side of a search: the best matching documents of one plugin,
/// filtered by companion and data class when the query asks for it. With
/// `include_shared` the shared (`companion_id IS NULL`) documents match
/// alongside the companion's own.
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

/// List mode: every document of one plugin the companion, `include_shared`
/// and data class filters allow, newest first and then by id, skipping the
/// `offset` documents a previous page already showed.
const LIST_SEARCH: &str = "SELECT id, companion_id, data_class, text, metadata_json,
        embedding_space_id, updated_at
    FROM plugin_index
    WHERE plugin_id = ?1
      AND (?2 IS NULL OR companion_id = ?2 OR (?3 AND companion_id IS NULL))
      AND (?4 IS NULL OR data_class = ?4)
    ORDER BY updated_at DESC, id ASC
    LIMIT ?5 OFFSET ?6";

/// The search rows of every plugin, and of one plugin, for an erasure.
const FTS_OF_EVERY_CONVERSATION: &str = "DELETE FROM plugin_index_fts WHERE EXISTS (
    SELECT 1 FROM plugin_index i
    WHERE i.plugin_id = plugin_index_fts.plugin_id
      AND i.id = plugin_index_fts.doc_id
      AND i.data_class = 'conversation')";

/// The documents of every plugin an erasure takes.
const DOCS_OF_EVERY_CONVERSATION: &str =
    "DELETE FROM plugin_index WHERE data_class = 'conversation'";

/// The search rows of one companion's conversation data.
const FTS_OF_COMPANION_CONVERSATION: &str = "DELETE FROM plugin_index_fts WHERE EXISTS (
    SELECT 1 FROM plugin_index i
    WHERE i.plugin_id = plugin_index_fts.plugin_id
      AND i.id = plugin_index_fts.doc_id
      AND i.data_class = 'conversation' AND i.companion_id = ?1)";

/// The documents of one companion's conversation data.
const DOCS_OF_COMPANION_CONVERSATION: &str =
    "DELETE FROM plugin_index WHERE data_class = 'conversation' AND companion_id = ?1";

/// The search rows of one document.
const FTS_OF_ONE: &str = "DELETE FROM plugin_index_fts WHERE plugin_id = ?1 AND doc_id = ?2";

/// The one document a delete names.
const DOCS_OF_ONE: &str = "DELETE FROM plugin_index WHERE plugin_id = ?1 AND id = ?2";

/// The search rows of every document of one plugin.
const FTS_OF_ONE_PLUGIN: &str = "DELETE FROM plugin_index_fts WHERE plugin_id = ?1";

/// The conversation-class search rows of one plugin.
const FTS_OF_PLUGIN_CONVERSATION: &str = "DELETE FROM plugin_index_fts
    WHERE plugin_id = ?1 AND doc_id IN (
        SELECT id FROM plugin_index WHERE plugin_id = ?1 AND data_class = 'conversation')";

/// Every document of one plugin.
const DOCS_OF_ONE_PLUGIN: &str = "DELETE FROM plugin_index WHERE plugin_id = ?1";

/// The conversation-class documents of one plugin.
const DOCS_OF_PLUGIN_CONVERSATION: &str =
    "DELETE FROM plugin_index WHERE plugin_id = ?1 AND data_class = 'conversation'";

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
    connection.execute(FTS_OF_ONE, params![plugin_id.as_str(), doc.id])?;
    let tokens = tokenize_columns(&doc.text);
    connection.execute(
        "INSERT INTO plugin_index_fts (plugin_id, doc_id, unigrams, bigrams) VALUES (?1, ?2, ?3, ?4)",
        params![plugin_id.as_str(), doc.id, tokens.unigrams, tokens.bigrams],
    )?;
    Ok(())
}

/// Removes one document and its search tokens.
fn delete_document(connection: &Connection, plugin_id: &PluginId, id: &str) -> Result<()> {
    connection.execute(FTS_OF_ONE, params![plugin_id.as_str(), id])?;
    connection.execute(DOCS_OF_ONE, params![plugin_id.as_str(), id])?;
    Ok(())
}

/// Erases the conversation-class rows of one plugin, or every row of it.
pub(crate) fn erase_plugin_rows(
    connection: &Connection,
    plugin_id: &PluginId,
    include_settings: bool,
) -> Result<()> {
    let (search, documents) = if include_settings {
        (FTS_OF_ONE_PLUGIN, DOCS_OF_ONE_PLUGIN)
    } else {
        (FTS_OF_PLUGIN_CONVERSATION, DOCS_OF_PLUGIN_CONVERSATION)
    };
    connection.execute(search, params![plugin_id.as_str()])?;
    connection.execute(documents, params![plugin_id.as_str()])?;
    Ok(())
}

/// Erases the conversation-class rows of every plugin, or of one companion,
/// inside the caller's transaction. The search rows go first, while the
/// documents they point at still name them.
pub(crate) fn erase_conversation_rows(
    connection: &Connection,
    companion_id: Option<&CompanionId>,
) -> Result<()> {
    match companion_id {
        Some(id) => {
            connection.execute(FTS_OF_COMPANION_CONVERSATION, params![id.as_str()])?;
            connection.execute(DOCS_OF_COMPANION_CONVERSATION, params![id.as_str()])?;
        }
        None => {
            connection.execute(FTS_OF_EVERY_CONVERSATION, [])?;
            connection.execute(DOCS_OF_EVERY_CONVERSATION, [])?;
        }
    }
    Ok(())
}

/// Rebuilds `plugin_index_fts` from `plugin_index` when row counts diverge
/// (for example after a tokenizer migration recreated the FTS table).
pub(crate) fn rebuild_plugin_index_if_needed(connection: &mut Connection) -> Result<()> {
    let docs: i64 =
        connection.query_row("SELECT COUNT(*) FROM plugin_index", [], |row| row.get(0))?;
    let indexed: i64 =
        connection.query_row("SELECT COUNT(*) FROM plugin_index_fts", [], |row| {
            row.get(0)
        })?;
    if docs == indexed {
        return Ok(());
    }
    tracing::info!(docs, indexed, "rebuilding the plugin search index");
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM plugin_index_fts", [])?;
    let stored = {
        let mut statement = tx.prepare("SELECT plugin_id, id, text FROM plugin_index")?;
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
    for (plugin_id, doc_id, text) in stored {
        let tokens = tokenize_columns(&text);
        tx.execute(
            "INSERT INTO plugin_index_fts (plugin_id, doc_id, unigrams, bigrams)
             VALUES (?1, ?2, ?3, ?4)",
            params![plugin_id, doc_id, tokens.unigrams, tokens.bigrams],
        )?;
    }
    tx.commit()?;
    Ok(())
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
            let id: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok(CachedVector {
                id,
                vector: decode_vector(&blob),
                companion_id: row.get(2)?,
                data_class: row.get(3)?,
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
    let list = placeholders_from(2, ids.len());
    let sql = format!(
        "SELECT id, companion_id, data_class, text, metadata_json, embedding_space_id, updated_at
         FROM plugin_index WHERE plugin_id = ?1 AND id IN ({list})"
    );
    let mut values: Vec<String> = Vec::with_capacity(ids.len() + 1);
    values.push(plugin_id.as_str().to_owned());
    values.extend(ids.iter().cloned());
    let mut statement = connection.prepare(&sql)?;
    let rows = statement
        .query_map(params_from_iter(values), hit_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut documents = HashMap::with_capacity(rows.len());
    for hit in rows {
        if matches_filters(&hit, query) {
            documents.insert(hit.id.clone(), hit);
        }
    }
    Ok(documents)
}

/// Whether one hit passes the companion and data class a query asks for.
fn matches_filters(hit: &PluginIndexHit, query: &PluginIndexQuery) -> bool {
    allowed(
        query,
        hit.companion_id.as_ref().map(CompanionId::as_str),
        &hit.data_class,
    )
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
        Some(data_class_wanted) => data_class == data_class_wanted,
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
        *scores.entry(id.as_str()).or_default() += rank_score(rank);
    }
    for (rank, (id, _)) in vector_hits.iter().enumerate() {
        *scores.entry(id.as_str()).or_default() += rank_score(rank);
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

/// What one rank contributes: `1/(60+rank)`, with ranks counted from one.
fn rank_score(rank: usize) -> f64 {
    1.0 / (RRF_K + rank as f64 + 1.0)
}

/// The cosine similarity of two embeddings, zero when they cannot be compared.
fn cosine(left: &[f32], right: &[f32]) -> f32 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut left_norm = 0.0;
    let mut right_norm = 0.0;
    for (left, right) in left.iter().zip(right) {
        dot += left * right;
        left_norm += left * left;
        right_norm += right * right;
    }
    let scale = left_norm.sqrt() * right_norm.sqrt();
    if scale == 0.0 { 0.0 } else { dot / scale }
}

/// Packs an embedding into the little-endian `f32` bytes a BLOB holds.
fn encode_vector(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size_of_val(vector));
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::other;
    use crate::plugin_kv::DATA_CLASS_SETTINGS;

    const NOW: &str = "2026-01-01T00:00:00Z";

    fn plugin() -> PluginId {
        PluginId::from("ene.memory")
    }

    fn companion(id: &str) -> CompanionId {
        CompanionId::from(id)
    }

    /// The ids one search returns, in the order it ranks them.
    async fn ids_of(store: &CoreStore, query: &PluginIndexQuery) -> Vec<String> {
        match store.search_plugin_index(&plugin(), query).await {
            Ok(hits) => hits.into_iter().map(|hit| hit.id).collect(),
            Err(error) => panic!("search failed: {error}"),
        }
    }

    /// The same ids, sorted, for a search whose order is not the point.
    async fn found(store: &CoreStore, query: &PluginIndexQuery) -> Vec<String> {
        let mut ids = ids_of(store, query).await;
        ids.sort();
        ids
    }

    /// The listed ids as owned strings, for comparing with a search result.
    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    async fn put(store: &CoreStore, doc: PluginIndexDoc) -> Result<()> {
        store.put_plugin_index(&plugin(), &doc, NOW).await
    }

    async fn put_at(store: &CoreStore, doc: PluginIndexDoc, now: &str) -> Result<()> {
        store.put_plugin_index(&plugin(), &doc, now).await
    }

    #[tokio::test]
    async fn a_document_roundtrips_with_its_vector() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let mut doc = PluginIndexDoc::new("memory-1", "猫の予定")
            .of_companion(&companion("ene"))
            .with_embedding(vec![0.5, -0.25], "bge-m3");
        doc.metadata_json = "{\"weight\":2}".to_owned();
        put(&store, doc.clone()).await?;
        let stored = store
            .get_plugin_index(&plugin(), "memory-1")
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("document missing")))?;
        assert_eq!(stored, doc);
        assert!(store.get_plugin_index(&plugin(), "ghost").await?.is_none());
        // Plugins never see each other's documents.
        assert!(
            store
                .get_plugin_index(&PluginId::from("ene.other"), "memory-1")
                .await?
                .is_none()
        );

        // Writing the same id again replaces the document and its tokens.
        let replaced = PluginIndexDoc::new("memory-1", "買い物リスト");
        put(&store, replaced.clone()).await?;
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::full_text("猫の予定", 10))
                .await
                .len(),
            0
        );
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::full_text("買い物", 10)).await,
            strings(&["memory-1"])
        );

        // Deleting is idempotent and takes the tokens with the document.
        store.delete_plugin_index(&plugin(), "memory-1").await?;
        store.delete_plugin_index(&plugin(), "memory-1").await?;
        assert!(
            store
                .get_plugin_index(&plugin(), "memory-1")
                .await?
                .is_none()
        );
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::full_text("買い物", 10))
                .await
                .len(),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn japanese_queries_of_one_and_two_characters_match() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for (id, text) in [
            ("cat", "猫が好きだ"),
            ("plan", "明日の予定を確認する"),
            ("akiba", "秋葉原で買い物"),
            ("station", "東京駅で待ち合わせ"),
            ("english", "Rustで書いた記憶"),
        ] {
            put(&store, PluginIndexDoc::new(id, text)).await?;
        }
        for (query, expected) in [
            ("猫", vec!["cat"]),
            ("予定", vec!["plan"]),
            ("秋葉原", vec!["akiba"]),
            ("東京", vec!["station"]),
            ("京駅", vec!["station"]),
            ("Rust", vec!["english"]),
            ("rust", vec!["english"]),
            ("存在しない語", vec![]),
        ] {
            assert_eq!(
                found(&store, &PluginIndexQuery::full_text(query, 10)).await,
                strings(&expected),
                "query {query}"
            );
        }
        Ok(())
    }

    /// Three documents of one embedding space: two about the same meeting, one
    /// about shopping.
    async fn hybrid_fixture(store: &CoreStore) -> Result<()> {
        for doc in [
            PluginIndexDoc::new("meeting", "会議の予定").with_embedding(vec![1.0, 0.0], "space"),
            PluginIndexDoc::new("minutes", "会議の議事録").with_embedding(vec![0.9, 0.1], "space"),
            PluginIndexDoc::new("shopping", "買い物リスト").with_embedding(vec![0.0, 1.0], "space"),
        ] {
            put(store, doc).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_hybrid_search_ranks_a_document_both_sides_found_first() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        hybrid_fixture(&store).await?;

        // The text side alone finds the one document holding the word.
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::full_text("予定", 10)).await,
            strings(&["meeting"])
        );
        // The vector side alone ranks by cosine similarity, nearest first.
        assert_eq!(
            ids_of(
                &store,
                &PluginIndexQuery::vector(vec![1.0, 0.0], "space", 10)
            )
            .await,
            strings(&["meeting", "minutes"])
        );
        // A hybrid search fuses both, so the document both sides rank first
        // leads the one only the vector side found.
        let mut query = PluginIndexQuery::full_text("予定", 10);
        query.embedding = Some(vec![1.0, 0.0]);
        query.embedding_space_id = Some("space".to_owned());
        let hits = store.search_plugin_index(&plugin(), &query).await?;
        assert_eq!(
            hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
            ["meeting", "minutes"]
        );
        assert!(hits[0].score > hits[1].score);
        assert_eq!(hits[0].text, "会議の予定");

        // Vectors of another space are never compared with these.
        assert_eq!(
            ids_of(
                &store,
                &PluginIndexQuery::vector(vec![1.0, 0.0], "other", 10)
            )
            .await
            .len(),
            0
        );
        // A query with neither side lists every document, newest first.
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::new(10)).await,
            strings(&["meeting", "minutes", "shopping"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn searches_honour_the_companion_and_data_class_filters() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        put(
            &store,
            PluginIndexDoc::new("ene-1", "予定を立てる").of_companion(&companion("ene")),
        )
        .await?;
        put(
            &store,
            PluginIndexDoc::new("mio-1", "予定を消す").of_companion(&companion("mio")),
        )
        .await?;
        put(
            &store,
            PluginIndexDoc::new("rule", "予定の作り方").as_setting(),
        )
        .await?;

        let mut query = PluginIndexQuery::full_text("予定", 10);
        assert_eq!(
            found(&store, &query).await,
            strings(&["ene-1", "mio-1", "rule"])
        );
        query.companion_id = Some(companion("ene"));
        assert_eq!(found(&store, &query).await, strings(&["ene-1"]));
        query.companion_id = None;
        query.data_class = Some(DATA_CLASS_SETTINGS.to_owned());
        assert_eq!(found(&store, &query).await, strings(&["rule"]));
        Ok(())
    }

    /// One companion's document, one shared document and another companion's
    /// document, all matching the same text and embedding space.
    async fn shared_fixture(store: &CoreStore) -> Result<()> {
        for doc in [
            PluginIndexDoc::new("ene-1", "予定を立てる")
                .of_companion(&companion("ene"))
                .with_embedding(vec![1.0, 0.0], "space"),
            PluginIndexDoc::new("shared-1", "予定の作り方").with_embedding(vec![0.9, 0.1], "space"),
            PluginIndexDoc::new("mio-1", "予定を消す")
                .of_companion(&companion("mio"))
                .with_embedding(vec![0.8, 0.2], "space"),
        ] {
            put(store, doc).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn include_shared_reads_the_companion_and_shared_documents() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        shared_fixture(&store).await?;

        // Full-text search: the companion's own plus the shared documents,
        // never the other companion's.
        let mut query = PluginIndexQuery::full_text("予定", 10);
        query.companion_id = Some(companion("ene"));
        query.include_shared = true;
        assert_eq!(found(&store, &query).await, strings(&["ene-1", "shared-1"]));
        query.include_shared = false;
        assert_eq!(found(&store, &query).await, strings(&["ene-1"]));
        query.companion_id = None;
        query.include_shared = true;
        assert_eq!(
            found(&store, &query).await,
            strings(&["ene-1", "mio-1", "shared-1"])
        );

        // Vector search applies the same companion filter.
        let mut query = PluginIndexQuery::vector(vec![1.0, 0.0], "space", 10);
        query.companion_id = Some(companion("ene"));
        query.include_shared = true;
        assert_eq!(found(&store, &query).await, strings(&["ene-1", "shared-1"]));
        query.include_shared = false;
        assert_eq!(found(&store, &query).await, strings(&["ene-1"]));

        // List mode applies it too, ordered by id while the timestamps tie.
        let mut query = PluginIndexQuery::new(10);
        query.companion_id = Some(companion("ene"));
        query.include_shared = true;
        assert_eq!(
            ids_of(&store, &query).await,
            strings(&["ene-1", "shared-1"])
        );
        query.include_shared = false;
        assert_eq!(ids_of(&store, &query).await, strings(&["ene-1"]));
        query.companion_id = None;
        query.include_shared = true;
        assert_eq!(
            ids_of(&store, &query).await,
            strings(&["ene-1", "mio-1", "shared-1"])
        );
        Ok(())
    }

    #[tokio::test]
    async fn list_mode_orders_by_updated_at_then_id_and_respects_the_limit() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        put_at(
            &store,
            PluginIndexDoc::new("b", "二番目"),
            "2026-01-02T00:00:00Z",
        )
        .await?;
        put_at(
            &store,
            PluginIndexDoc::new("a", "同じ時刻"),
            "2026-01-02T00:00:00Z",
        )
        .await?;
        put_at(
            &store,
            PluginIndexDoc::new("c", "最も新しい"),
            "2026-01-03T00:00:00Z",
        )
        .await?;

        // Newest first; one timestamp tie breaks by id ascending.
        let hits = store
            .search_plugin_index(&plugin(), &PluginIndexQuery::new(10))
            .await?;
        assert_eq!(
            hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
        assert!(hits.iter().all(|hit| hit.score == 1.0));

        // The limit caps the page.
        let hits = store
            .search_plugin_index(&plugin(), &PluginIndexQuery::new(2))
            .await?;
        assert_eq!(
            hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
            ["c", "a"]
        );

        // Paging by offset walks that same order, so a page that reads the
        // unchanged documents again neither repeats nor skips one.
        let mut page = PluginIndexQuery::new(2);
        page.offset = 2;
        assert_eq!(ids_of(&store, &page).await, strings(&["b"]));
        page.offset = 3;
        assert_eq!(ids_of(&store, &page).await, Vec::<String>::new());
        // A search ranks from the start, so the offset is only a listing's.
        let mut searching = PluginIndexQuery::full_text("最も新しい", 10);
        searching.offset = 1;
        assert_eq!(ids_of(&store, &searching).await, strings(&["c"]));
        Ok(())
    }

    #[tokio::test]
    async fn vector_candidates_survive_the_companion_filter() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        // Three of another companion's vectors outrank the one document this
        // query may see, so a candidate list truncated to the page would
        // filter down to nothing.
        for (id, vector) in [
            ("mio-1", vec![1.0, 0.0]),
            ("mio-2", vec![0.99, 0.01]),
            ("mio-3", vec![0.98, 0.02]),
        ] {
            put(
                &store,
                PluginIndexDoc::new(id, "予定")
                    .of_companion(&companion("mio"))
                    .with_embedding(vector, "space"),
            )
            .await?;
        }
        put(
            &store,
            PluginIndexDoc::new("ene-1", "予定")
                .of_companion(&companion("ene"))
                .with_embedding(vec![0.5, 0.5], "space"),
        )
        .await?;

        let mut query = PluginIndexQuery::vector(vec![1.0, 0.0], "space", 1);
        query.companion_id = Some(companion("ene"));
        assert_eq!(ids_of(&store, &query).await, strings(&["ene-1"]));
        Ok(())
    }

    #[tokio::test]
    async fn a_companion_keeps_every_vector_hit_behind_a_busier_neighbour() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        // `mio` owns sixty vectors that beat every one of `ene`'s, which is far
        // more than the slack a page gathers: the filter runs before the
        // ranking is cut, so `ene` still gets its own hits.
        for index in 0..60 {
            put(
                &store,
                PluginIndexDoc::new(format!("mio-{index:02}"), "予定")
                    .of_companion(&companion("mio"))
                    .with_embedding(vec![1.0, index as f32 / 1_000.0], "space"),
            )
            .await?;
        }
        for index in 0..3 {
            put(
                &store,
                PluginIndexDoc::new(format!("ene-{index}"), "予定")
                    .of_companion(&companion("ene"))
                    .with_embedding(vec![0.4, 0.9], "space"),
            )
            .await?;
        }

        let mut query = PluginIndexQuery::vector(vec![1.0, 0.0], "space", 3);
        query.companion_id = Some(companion("ene"));
        assert_eq!(
            found(&store, &query).await,
            strings(&["ene-0", "ene-1", "ene-2"]),
            "another companion's higher scores never crowd this companion out"
        );
        // The data class filter runs before the ranking too.
        query.companion_id = None;
        query.data_class = Some(DATA_CLASS_SETTINGS.to_owned());
        assert_eq!(
            found(&store, &query).await,
            Vec::<String>::new(),
            "conversation vectors are not settings"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_blank_text_lists_the_documents_instead_of_searching_for_nothing() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        put(
            &store,
            PluginIndexDoc::new("walk", "川を歩いた").of_companion(&companion("ene")),
        )
        .await?;

        // A settings screen sends `?q=` with nothing after it, which means the
        // whole page: an empty or blank query is list mode, never a search.
        for blank in ["", "   "] {
            let hits = store
                .search_plugin_index(
                    &plugin(),
                    &PluginIndexQuery {
                        text: Some(blank.to_owned()),
                        limit: 10,
                        ..PluginIndexQuery::default()
                    },
                )
                .await?;
            assert_eq!(
                hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
                ["walk"],
                "a blank query lists the documents the filters allow"
            );
            assert_eq!(hits[0].score, 1.0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_page_paginates_past_a_hundred_hits_up_to_two_hundred_and_fifty() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for index in 0..260 {
            put(
                &store,
                PluginIndexDoc::new(format!("memory-{index:03}"), "覚えている"),
            )
            .await?;
        }

        // A settings page reads `MAX_PAGE = 200` items plus one to tell a full
        // page from the last one, so a search must return more than 100.
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::new(201)).await.len(),
            201,
            "a page of 200 and a lookahead hit are returned, not clamped to 100"
        );
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::new(250)).await.len(),
            250,
            "250 is the ceiling"
        );
        // The text side obeys the same ceiling.
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::full_text("覚えている", 250))
                .await
                .len(),
            250
        );
        Ok(())
    }

    #[tokio::test]
    async fn erasing_a_plugin_index_keeps_settings_until_asked_for_them() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        put(
            &store,
            PluginIndexDoc::new("memory", "予定").with_embedding(vec![1.0], "space"),
        )
        .await?;
        put(&store, PluginIndexDoc::new("rule", "設定").as_setting()).await?;

        // A vector search loads the cache before the erasure.
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::vector(vec![1.0], "space", 10)).await,
            strings(&["memory"])
        );
        store.erase_plugin_index(&plugin(), false).await?;
        assert!(store.get_plugin_index(&plugin(), "memory").await?.is_none());
        assert!(store.get_plugin_index(&plugin(), "rule").await?.is_some());
        // The erased document never comes back out of the vector cache.
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::vector(vec![1.0], "space", 10))
                .await
                .len(),
            0
        );

        store.erase_plugin_index(&plugin(), true).await?;
        assert!(store.get_plugin_index(&plugin(), "rule").await?.is_none());
        assert_eq!(
            ids_of(&store, &PluginIndexQuery::full_text("設定", 10))
                .await
                .len(),
            0
        );
        Ok(())
    }
}
