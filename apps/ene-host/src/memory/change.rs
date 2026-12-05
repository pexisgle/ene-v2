use super::{MemoryRow, insert, validate_fact};
use crate::{
    actor::{Actor, id},
    error::{invalid, missing},
    store,
};
use anyhow::Result;
use ene_rpc::{self as w, memory_change::Operation, memory_change_result::Status};
use sqlx::SqliteConnection;

pub(crate) async fn change_memory(
    actor: &mut Actor,
    request: w::MemoryChange,
) -> Result<w::MemoryChangeResult> {
    let mut value = request
        .memory
        .into_option()
        .ok_or_else(|| invalid("memory required"))?;
    let operation = request
        .operation
        .as_known()
        .ok_or_else(|| invalid("invalid memory operation"))?;
    actor.companion(&value.companion_id).await?;
    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    if operation == Operation::Remember {
        validate_fact(&value.text, value.importance)?;
        value.id = id();
        value.revision = 1;
        insert(&mut tx, &value, None).await?;
    } else {
        let previous = sqlx::query_as::<_, MemoryRow>(
            "SELECT m.* FROM memories m WHERE id=? AND (companion_id=? OR shared=1)",
        )
        .bind(&value.id)
        .bind(&value.companion_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| missing("memory not found"))?;
        value = change(&mut tx, operation, previous.into(), &value).await?;
    }
    let result = if operation == Operation::Erase {
        w::MemoryChangeResult {
            status: Status::Erased.into(),
            ..Default::default()
        }
    } else {
        w::MemoryChangeResult {
            status: Status::Applied.into(),
            memory: Some(value).into(),
            ..Default::default()
        }
    };
    tx.commit().await?;
    if operation == Operation::Erase {
        store::flush_erasure(&actor.db).await?;
    }
    Ok(result)
}

async fn change(
    db: &mut SqliteConnection,
    operation: Operation,
    mut old: w::Memory,
    new: &w::Memory,
) -> Result<w::Memory> {
    match operation {
        Operation::Correct => {
            validate_fact(&new.text, new.importance)?;
            let replacement = w::Memory {
                id: id(),
                revision: 1,
                companion_id: old.companion_id.clone(),
                shared: old.shared,
                text: new.text.clone(),
                importance: new.importance,
                provenance: new.provenance.clone(),
                ..Default::default()
            };
            insert(db, &replacement, Some(&old.id)).await?;
            return Ok(replacement);
        }
        Operation::Forget => old.importance = 0,
        Operation::Share => {
            old.shared = new.shared;
            if !old.shared {
                old.companion_id.clone_from(&new.companion_id);
            }
        }
        Operation::Erase => {
            sqlx::query("DELETE FROM memories WHERE id=?")
                .bind(&old.id)
                .execute(db)
                .await?;
            return Ok(w::Memory {
                id: old.id,
                ..Default::default()
            });
        }
        _ => return Err(invalid("invalid memory operation")),
    }
    old.revision += 1;
    sqlx::query("UPDATE memories SET importance=?,shared=?,companion_id=?,revision=?,updated_at=unixepoch(),last_used=unixepoch() WHERE id=?")
        .bind(old.importance).bind(old.shared).bind(&old.companion_id).bind(old.revision).bind(&old.id).execute(db).await?;
    Ok(old)
}
