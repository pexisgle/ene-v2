use super::{MemoryRow, insert, validate_fact};
use crate::{
    actor::{Actor, id},
    error::{conflict, invalid, missing},
    store,
};
use anyhow::{Result, ensure};
use ene_rpc::{self as w, event::Payload, memory_change::Operation, memory_change_result::Status};
use sqlx::{SqliteConnection, SqlitePool};

pub(super) async fn apply(
    actor: &mut Actor,
    request: w::MemoryChange,
) -> Result<w::MemoryChangeResult> {
    let key = store::key(request.mutation.as_option())?;
    let hash = store::fingerprint(&("change_memory", &request))?;
    let mut value = request
        .memory
        .into_option()
        .ok_or_else(|| invalid("memory required"))?;
    let operation = request
        .operation
        .as_known()
        .ok_or_else(|| invalid("invalid memory operation"))?;
    actor.companion(&value.companion_id).await?;
    let erased = w::MemoryChangeResult {
        status: Status::Erased.into(),
        ..Default::default()
    };

    let mut tx = actor.db.begin_with("BEGIN IMMEDIATE").await?;
    let receipt_erased = sqlx::query_scalar::<_, bool>("SELECT erased FROM receipts WHERE key=?")
        .bind(&key.request_key)
        .fetch_optional(&mut *tx)
        .await?;
    if receipt_erased == Some(true) {
        tx.commit().await?;
        checkpoint(&actor.db).await?;
        actor.emit(Payload::Notice(Box::new(w::Notice {
            companion_id: value.companion_id,
            memory_status: Status::Erased.into(),
            ..Default::default()
        })));
        return Ok(erased);
    }
    if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
        return Ok(saved);
    }
    if operation == Operation::Remember {
        validate_fact(&value.text, value.importance)?;
        value.id = id();
        value.revision = 1;
        insert(&mut tx, &value).await?;
    } else {
        let previous = sqlx::query_as::<_, MemoryRow>(
            "SELECT m.id,m.companion_id,m.revision,m.shared,m.text,m.importance,m.provenance,m.superseded_by,m.last_used FROM memories m WHERE id=? AND (companion_id=? OR shared=1)"
        ).bind(&value.id).bind(&value.companion_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| missing("memory not found"))?;
        if previous.revision != key.revision {
            return Err(conflict("memory changed"));
        }
        value = change(&mut tx, operation, previous.into(), &value).await?;
    }
    let memory_id = value.id.clone();
    let result = if operation == Operation::Erase {
        sqlx::query("INSERT INTO receipts(key,erased) VALUES(?,1)")
            .bind(&key.request_key)
            .execute(&mut *tx)
            .await?;
        erased
    } else {
        let applied = w::MemoryChangeResult {
            status: Status::Applied.into(),
            memory: Some(value).into(),
            ..Default::default()
        };
        store::acknowledge(&mut tx, &key.request_key, &hash, &applied).await?;
        applied
    };
    tx.commit().await?;
    actor.models.vectors.evict(&memory_id);
    if operation == Operation::Erase {
        checkpoint(&actor.db).await?;
    }
    Ok(result)
}

async fn checkpoint(db: &SqlitePool) -> Result<()> {
    let busy = sqlx::query_scalar::<_, i64>("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(db)
        .await?;
    ensure!(busy == 0, "could not flush erased memory");
    Ok(())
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
            insert(&mut *db, &replacement).await?;
            sqlx::query("UPDATE memories SET importance=min(importance,2),superseded_by=?,revision=revision+1,updated_at=unixepoch() WHERE id=?")
                .bind(&replacement.id).bind(&old.id).execute(db).await?;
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
            sqlx::query("DELETE FROM memory_embeddings WHERE memory_id=?")
                .bind(&old.id)
                .execute(&mut *db)
                .await?;
            sqlx::query("DELETE FROM memories WHERE id=?")
                .bind(&old.id)
                .execute(&mut *db)
                .await?;
            sqlx::query(
                "UPDATE receipts SET erased=1,fingerprint=NULL,response=NULL
                 WHERE json_extract(response,'$.memory.id')=?",
            )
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
