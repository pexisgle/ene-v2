use crate::{
    actor::{Actor, now},
    configuration::save,
    error::invalid,
    model::{Model, Models},
    store,
};
use anyhow::Result;
use ene_core::mind::{recall_rank, recall_score};
use ene_rpc::{self as w, model_selection::Role};
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use std::{collections::HashMap, time::Duration};
use tokio_util::sync::CancellationToken;

mod change;
mod reflection;

pub(crate) use reflection::{ReflectionProgress, memories as reflection_memories};

#[derive(Clone, FromRow)]
pub(crate) struct MemoryRow {
    id: String,
    companion_id: String,
    revision: i64,
    shared: bool,
    text: String,
    importance: u8,
    provenance: String,
    superseded_by: Option<String>,
    last_used: i64,
}

impl From<MemoryRow> for w::Memory {
    fn from(row: MemoryRow) -> Self {
        Self {
            id: row.id,
            companion_id: row.companion_id,
            revision: row.revision,
            shared: row.shared,
            text: row.text,
            importance: row.importance.into(),
            provenance: row.provenance,
            superseded_by: row.superseded_by.unwrap_or_default(),
            ..Default::default()
        }
    }
}

/// Characters that end a token. They are all ASCII or full-width punctuation,
/// so no word boundary is lost when a query mixes Japanese and Latin text.
const SEPARATORS: [char; 28] = [
    ',', '.', '、', '。', '!', '?', '！', '？', ':', ';', '「', '」', '(', ')', '（', '）', '[',
    ']', '【', '】', '・', '…', '/', '\\', '"', '\'', '“', '”',
];

const TERM_LIMIT: usize = 16;

/// Characters of pinned memory a single recall may carry. Counting characters
/// rather than UTF-8 bytes keeps a Japanese fact from costing three times the
/// budget of the same fact in Latin script.
const PINNED_CHARS: usize = 3000;

/// How often the host embeds memories the current model has not seen yet.
const BACKFILL_INTERVAL: Duration = Duration::from_secs(30);

fn wide(character: char) -> bool {
    let code = u32::from(character);
    (0x3000..=0x30FF).contains(&code)
        || (0x3400..=0x4DBF).contains(&code)
        || (0x4E00..=0x9FFF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0xFF00..=0xFFEF).contains(&code)
}

fn quoted(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

/// Terms for the `trigram` FTS5 index. ASCII words stay whole, while CJK runs
/// become overlapping three-character windows: a spaced query such as
/// `苺ミルクは好き` then still matches a stored `苺ミルクが好き` through `ミルク`,
/// where a single phrase would fail on the differing particle.
fn fts_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for token in
        query.split(|character: char| character.is_whitespace() || SEPARATORS.contains(&character))
    {
        if terms.len() >= TERM_LIMIT {
            break;
        }
        if token.chars().count() < 3 {
            continue;
        }
        if token.chars().any(wide) {
            let characters: Vec<char> = token.chars().collect();
            for window in characters.windows(3) {
                if terms.len() < TERM_LIMIT {
                    terms.push(quoted(&window.iter().collect::<String>()));
                }
            }
        } else {
            terms.push(quoted(token));
        }
    }
    terms
}

async fn search(
    db: &mut SqliteConnection,
    companion: &str,
    query: &str,
    minimum: u8,
    limit: u32,
    include_superseded: bool,
) -> Result<Vec<MemoryRow>> {
    let query = query.trim();
    let terms = fts_terms(query);
    if !terms.is_empty() {
        // `?` binds `include_superseded`: corrected memories stay reachable for
        // explicit search while automatic recall only sees current ones.
        let rows: Vec<MemoryRow> = sqlx::query_as(
            "SELECT m.id,m.companion_id,m.revision,m.shared,m.text,m.importance,m.provenance,m.superseded_by,m.last_used FROM memory_fts JOIN memories m ON m.rowid=memory_fts.rowid
             WHERE memory_fts MATCH ? AND (m.companion_id=? OR m.shared=1) AND m.importance>=? AND (m.superseded_by IS NULL OR ?)
             ORDER BY rank,m.id LIMIT ?",
        )
        .bind(terms.join(" OR ")).bind(companion).bind(minimum).bind(include_superseded).bind(limit)
        .fetch_all(&mut *db).await?;
        if !rows.is_empty() {
            return Ok(rows);
        }
    }
    Ok(sqlx::query_as(
        "SELECT m.id,m.companion_id,m.revision,m.shared,m.text,m.importance,m.provenance,m.superseded_by,m.last_used FROM memories m WHERE (m.companion_id=? OR m.shared=1) AND m.importance>=? AND (m.superseded_by IS NULL OR ?)
         AND instr(lower(m.text), lower(?))>0 ORDER BY m.importance DESC,m.last_used DESC,m.id LIMIT ?",
    )
    .bind(companion).bind(minimum).bind(include_superseded).bind(query).bind(limit)
    .fetch_all(db).await?)
}

/// Keeps pinned memories in recency order while their characters fit the budget.
fn pinned_within(rows: impl IntoIterator<Item = MemoryRow>) -> HashMap<String, MemoryRow> {
    let mut remaining = PINNED_CHARS;
    let mut selected = HashMap::new();
    for row in rows {
        if let Some(left) = remaining.checked_sub(row.text.chars().count()) {
            remaining = left;
            selected.insert(row.id.clone(), row);
        }
    }
    selected
}

pub(crate) trait MemoryCommands {
    async fn mind(&self, companion: &str) -> Result<w::Mind>;
    async fn put_mind(&mut self, request: w::MindChange) -> Result<w::Mind>;
    async fn recall(&self, companion: &str, query: &str) -> Result<Vec<w::Memory>>;
    async fn visible_memories(
        &self,
        companion: &str,
        candidates: Vec<w::Memory>,
        include_inactive: bool,
    ) -> Result<Vec<w::Memory>>;
    async fn change_memory(&mut self, request: w::MemoryChange) -> Result<w::MemoryChangeResult>;
    async fn commit_reflection(
        &mut self,
        companion: &str,
        progress: ReflectionProgress,
    ) -> Result<()>;
}

impl MemoryCommands for Actor {
    async fn mind(&self, companion: &str) -> Result<w::Mind> {
        self.companion(companion).await?;
        let mut db = self.db.acquire().await?;
        Ok(store::get(&mut db, "mind", companion)
            .await?
            .unwrap_or_default())
    }

    async fn put_mind(&mut self, request: w::MindChange) -> Result<w::Mind> {
        self.companion(&request.companion_id).await?;
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("put_mind", &request))?;
        let mut mind = request
            .mind
            .into_option()
            .ok_or_else(|| invalid("state required"))?;
        if serde_json::to_vec(&mind)?.len() > 8000 {
            return Err(invalid("mind state exceeds size limit"));
        }
        mind.revision = key.revision + 1;
        mind.observed_at = now();
        save(&self.db, "mind", key, &request.companion_id, &hash, mind).await
    }

    async fn recall(&self, companion: &str, query: &str) -> Result<Vec<w::Memory>> {
        let mut db = self.db.acquire().await?;
        let pinned: Vec<MemoryRow> = sqlx::query_as(
            "SELECT m.id,m.companion_id,m.revision,m.shared,m.text,m.importance,m.provenance,m.superseded_by,m.last_used FROM memories m WHERE (companion_id=? OR shared=1) AND importance=10 AND superseded_by IS NULL
             ORDER BY max(last_used,updated_at) DESC,id LIMIT 64",
        ).bind(companion).fetch_all(&mut *db).await?;
        let selected = pinned_within(pinned);
        let lexical = search(&mut db, companion, query, 2, 50, false).await?;
        let keys: Vec<_> = lexical.iter().map(|row| &row.id).collect();
        let ranks = recall_rank([keys, Vec::new()]);
        let time = now();
        let mut relevant = lexical
            .iter()
            .filter(|row| !selected.contains_key(&row.id))
            .collect::<Vec<_>>();
        relevant.sort_by(|a, b| {
            let score =
                |row: &MemoryRow| recall_score(ranks[&row.id], row.importance, row.last_used, time);
            score(b).total_cmp(&score(a))
        });
        let mut pinned: Vec<_> = selected.into_values().collect();
        pinned.sort_by(|a, b| b.last_used.cmp(&a.last_used).then(a.id.cmp(&b.id)));
        Ok(pinned
            .into_iter()
            .chain(relevant.into_iter().take(6).cloned())
            .map(Into::into)
            .collect())
    }

    async fn visible_memories(
        &self,
        companion: &str,
        candidates: Vec<w::Memory>,
        include_inactive: bool,
    ) -> Result<Vec<w::Memory>> {
        let mut db = self.db.acquire().await?;
        let mut current = Vec::new();
        for memory in candidates {
            if sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM memories WHERE id=? AND revision=?
                 AND (companion_id=? OR shared=1) AND (? OR (importance>=2 AND superseded_by IS NULL)))",
            ).bind(&memory.id).bind(memory.revision).bind(companion).bind(include_inactive).fetch_one(&mut *db).await? {
                current.push(memory);
            }
        }
        Ok(current)
    }

    async fn change_memory(&mut self, request: w::MemoryChange) -> Result<w::MemoryChangeResult> {
        change::apply(self, request).await
    }

    async fn commit_reflection(
        &mut self,
        companion: &str,
        progress: ReflectionProgress,
    ) -> Result<()> {
        reflection::commit(self, companion, progress).await
    }
}

pub(crate) async fn search_memories(
    db: &SqlitePool,
    models: &Models,
    request: &w::MemoryQuery,
    cancel: &CancellationToken,
) -> Result<Vec<w::Memory>> {
    let companion = &request.companion_id;
    let query = request.query.trim();
    let limit = request.limit.clamp(1, 100);
    let lexical = {
        let mut read = db.acquire().await?;
        search(&mut read, companion, query, 0, limit, true).await?
    }
    .into_iter()
    .map(|row| {
        let last_used = row.last_used;
        (row.into(), last_used)
    })
    .collect::<Vec<_>>();
    Ok(match embedding_model(models, db, companion).await {
        Some(model) => {
            let hybrid = crate::vectors::Hybrid {
                companion,
                question: query,
                lexical,
                limit: usize::try_from(limit).unwrap_or(usize::MAX),
            };
            models
                .vectors
                .search_hybrid(db, &model, hybrid, cancel)
                .await
        }
        None => lexical.into_iter().map(|(memory, _)| memory).collect(),
    })
}

/// The embedding model a companion's recall and search use, when the operator
/// assigned one. `None` keeps every path lexical.
async fn embedding_model(models: &Models, db: &SqlitePool, companion: &str) -> Option<Model> {
    let mut read = db.acquire().await.ok()?;
    let companion: w::Companion = store::get(&mut read, "companion", companion).await.ok()??;
    let selection = companion
        .models
        .into_iter()
        .find(|selection| selection.role == Role::Embedding)?;
    let connection: w::Connection = store::get(&mut read, "connection", &selection.connection_id)
        .await
        .ok()??;
    drop(read);
    if !connection.enabled {
        return None;
    }
    models.model(selection, connection).await.ok()
}

/// Embeds what the companions' embedding models have not seen yet. The loop is
/// bounded per cycle so it never competes with the dialogue path, and it stops
/// with the host.
pub(crate) async fn backfill(models: Models, db: SqlitePool, shutdown: CancellationToken) {
    let mut timer = tokio::time::interval(BACKFILL_INTERVAL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = timer.tick() => {}
        }
        if let Err(error) = backfill_cycle(&models, &db, &shutdown).await {
            tracing::debug!(%error, "embedding backfill stopped early");
        }
    }
}

async fn backfill_cycle(
    models: &Models,
    db: &SqlitePool,
    shutdown: &CancellationToken,
) -> Result<()> {
    let companions: Vec<w::Companion> = {
        let mut read = db.acquire().await?;
        store::list(&mut read, "companion").await?
    };
    for companion in companions {
        if shutdown.is_cancelled() {
            break;
        }
        let Some(model) = embedding_model(models, db, &companion.id).await else {
            continue;
        };
        let stored = models
            .vectors
            .backfill_once(db, &model, &companion.id, shutdown)
            .await?;
        if stored > 0 {
            tracing::debug!(companion = %companion.id, stored, "embeddings stored");
        }
    }
    Ok(())
}

fn validate_fact(text: &str, importance: u32) -> Result<()> {
    if text.trim().is_empty() || text.len() > 2000 || importance > 10 {
        return Err(invalid(
            "memory must contain one fact and importance from 0 to 10",
        ));
    }
    Ok(())
}

async fn insert(db: &mut SqliteConnection, memory: &w::Memory) -> Result<()> {
    sqlx::query("INSERT INTO memories(id,companion_id,shared,revision,text,importance,provenance,updated_at,last_used) VALUES(?,?,?,?,?,?,?,unixepoch(),unixepoch())")
        .bind(&memory.id).bind(&memory.companion_id).bind(memory.shared).bind(memory.revision)
        .bind(&memory.text).bind(memory.importance).bind(&memory.provenance).execute(db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pinned(id: &str, text: String) -> MemoryRow {
        MemoryRow {
            id: id.into(),
            companion_id: "ene".into(),
            revision: 1,
            shared: false,
            text,
            importance: 10,
            provenance: String::new(),
            superseded_by: None,
            last_used: 0,
        }
    }

    #[test]
    fn pinned_memories_are_budgeted_by_characters() {
        let rows: Vec<MemoryRow> = (0..4)
            .map(|index| pinned(&format!("m{index}"), "あ".repeat(1000)))
            .collect();
        let selected = pinned_within(rows);
        assert_eq!(selected.len(), 3);
        assert!(selected.contains_key("m2"));
        assert!(!selected.contains_key("m3"));
    }

    #[test]
    fn a_latin_fact_costs_the_same_budget_per_character() {
        let rows = [
            pinned("ascii", "a".repeat(2000)),
            pinned("japanese", "あ".repeat(1000)),
        ];
        assert_eq!(pinned_within(rows).len(), 2);
    }
}
