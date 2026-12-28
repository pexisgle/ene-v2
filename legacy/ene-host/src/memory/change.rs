//! One change to what a companion remembers, whoever asked for it.

use super::{MemoryRow, insert, stated};
use crate::{
    actor::Actor,
    error::{invalid, missing},
    store,
};
use anyhow::{Result, ensure};
use ene_rpc::{self as w, memory_change::Change};
use sqlx::SqliteConnection;

/// Applies one change to what a companion remembers, and answers the memory as
/// it then stands.
pub(crate) async fn change(actor: &mut Actor, request: w::MemoryChange) -> Result<w::Memory> {
    let companion = request.companion_id;
    let change = request
        .change
        .ok_or_else(|| invalid("a memory change must say what changes"))?;
    actor.companion(&companion).await?;
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    let memory = match change {
        Change::Remember(new) => {
            let memory = stated(&companion, new.shared, new.fact.into_option())?;
            insert(&mut tx, &memory, None).await?;
            memory
        }
        Change::Correct(new) => {
            let old = visible(&mut tx, &companion, &new.id).await?;
            let memory = stated(&old.companion_id, old.shared, new.fact.into_option())?;
            insert(&mut tx, &memory, Some(&old.id)).await?;
            memory
        }
        Change::Forget(id) => {
            let memory = visible(&mut tx, &companion, &id).await?;
            let forgotten = w::Memory {
                importance: 0,
                ..memory
            };
            revise(&mut tx, forgotten).await?
        }
        Change::Share(new) => {
            let memory = visible(&mut tx, &companion, &new.id).await?;
            // Whoever stops sharing a memory keeps it.
            let owner = if new.shared {
                memory.companion_id.clone()
            } else {
                companion
            };
            let shared = w::Memory {
                companion_id: owner,
                shared: new.shared,
                ..memory
            };
            revise(&mut tx, shared).await?
        }
    };
    tx.commit().await?;
    Ok(memory)
}

/// Erases a memory a companion can see, from the database's files too.
pub(crate) async fn erase(actor: &mut Actor, request: w::MemoryErasure) -> Result<()> {
    actor.companion(&request.companion_id).await?;
    let erased = sqlx::query("DELETE FROM memories WHERE id=? AND (companion_id=? OR shared=1)")
        .bind(&request.id)
        .bind(&request.companion_id)
        .execute(&actor.db)
        .await?;
    ensure!(erased.rows_affected() > 0, missing("memory not found"));
    store::flush_erasure(&actor.db).await
}

/// The memory `id`, when `companion` can see it.
async fn visible(db: &mut SqliteConnection, companion: &str, id: &str) -> Result<w::Memory> {
    let row: Option<MemoryRow> =
        sqlx::query_as("SELECT * FROM memories WHERE id=? AND (companion_id=? OR shared=1)")
            .bind(id)
            .bind(companion)
            .fetch_optional(db)
            .await?;
    Ok(row.ok_or_else(|| missing("memory not found"))?.into())
}

/// Keeps `memory` as its own next revision.
async fn revise(db: &mut SqliteConnection, mut memory: w::Memory) -> Result<w::Memory> {
    memory.revision += 1;
    sqlx::query("UPDATE memories SET importance=?,shared=?,companion_id=?,revision=?,updated_at=unixepoch(),last_used=unixepoch() WHERE id=?")
        .bind(memory.importance).bind(memory.shared).bind(&memory.companion_id).bind(memory.revision).bind(&memory.id).execute(db).await?;
    Ok(memory)
}
