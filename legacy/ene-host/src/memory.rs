//! What a companion remembers and how it feels.

use crate::{
    actor::{Actor, id, now},
    error::invalid,
    store,
};
use anyhow::Result;
use ene_rpc as w;
use sqlx::{FromRow, SqliteConnection};

mod change;
mod recall;
pub(crate) mod reflection;
#[cfg(test)]
mod tests;
mod vectors;

pub(crate) use change::{change, erase};
#[cfg(test)]
pub(crate) use recall::find;
pub(crate) use recall::{recall, search};
pub(crate) use vectors::{Meaning, backfill};

#[derive(FromRow)]
struct MemoryRow {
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

pub(crate) async fn mind(actor: &Actor, companion: &str) -> Result<w::Mind> {
    actor.companion(companion).await?;
    let mut db = actor.db.acquire().await?;
    Ok(store::get::<w::Mind>(&mut db, companion)
        .await?
        .unwrap_or_default())
}

/// Forgets a companion's own memories and its mind, or every companion's
/// memories, minds and shared facts included. The vectors go with their memory.
pub(crate) async fn forget(db: &mut SqliteConnection, companion: Option<&str>) -> Result<()> {
    sqlx::query("DELETE FROM memories WHERE ?1 IS NULL OR (companion_id=?1 AND shared=0)")
        .bind(companion)
        .execute(&mut *db)
        .await?;
    store::forget::<w::Mind>(db, companion).await
}

pub(crate) async fn put_mind(actor: &mut Actor, request: w::MindChange) -> Result<w::Mind> {
    actor.companion(&request.companion_id).await?;
    let mut mind = request
        .mind
        .into_option()
        .ok_or_else(|| invalid("state required"))?;
    if serde_json::to_vec(&mind)?.len() > 8000 {
        return Err(invalid("mind state exceeds size limit"));
    }
    let mut db = actor.db.acquire().await?;
    let previous: Option<w::Mind> = store::get(&mut db, &request.companion_id).await?;
    mind.revision = previous.map_or(0, |mind| mind.revision) + 1;
    mind.observed_at = now();
    store::put(&mut db, &request.companion_id, &mind).await?;
    Ok(mind)
}

/// A new memory of `companion`, holding the fact it was given.
fn stated(companion: &str, shared: bool, fact: Option<w::MemoryFact>) -> Result<w::Memory> {
    let fact = fact.unwrap_or_default();
    let text = fact.text.trim();
    if text.is_empty() || text.len() > 2000 || fact.importance > 10 {
        return Err(invalid(
            "memory must contain one fact and importance from 0 to 10",
        ));
    }
    Ok(w::Memory {
        id: id(),
        revision: 1,
        companion_id: companion.into(),
        shared,
        text: text.into(),
        importance: fact.importance,
        provenance: fact.provenance,
        ..Default::default()
    })
}

async fn insert(
    db: &mut SqliteConnection,
    memory: &w::Memory,
    supersedes: Option<&str>,
) -> Result<()> {
    sqlx::query("INSERT INTO memories(id,companion_id,shared,revision,text,importance,provenance,updated_at,last_used) VALUES(?,?,?,?,?,?,?,unixepoch(),unixepoch())")
        .bind(&memory.id).bind(&memory.companion_id).bind(memory.shared).bind(memory.revision)
        .bind(&memory.text).bind(memory.importance).bind(&memory.provenance).execute(&mut *db).await?;
    if let Some(id) = supersedes {
        sqlx::query("UPDATE memories SET importance=min(importance,2),superseded_by=?,revision=revision+1,updated_at=unixepoch() WHERE id=?")
            .bind(&memory.id).bind(id).execute(db).await?;
    }
    Ok(())
}
