use super::{Actor, Result, invalid, store, w};
use serde::Serialize;
use sqlx::SqlitePool;

/// The records that remember a bundled character or companion the person
/// deleted, so the next start leaves it out instead of creating it again.
const DISMISSED: &str = "bundled_dismissed";

pub(crate) fn identifier(value: &str) -> Result<&str> {
    ene_core::id::validate_id(value).map_err(|_| invalid("invalid identifier"))?;
    Ok(value)
}

/// The record id that marks one bundled record as deleted.
pub(crate) fn dismissal(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

/// Whether the person deleted the bundled record `kind`/`id`.
pub(crate) async fn dismissed(
    db: &mut sqlx::SqliteConnection,
    kind: &str,
    id: &str,
) -> Result<bool> {
    Ok(store::get::<bool>(db, DISMISSED, &dismissal(kind, id))
        .await?
        .unwrap_or_default())
}

/// Remembers a bundled record the person deleted, so it stays deleted.
pub(crate) async fn dismiss(db: &mut sqlx::SqliteConnection, kind: &str, id: &str) -> Result<()> {
    store::put(db, DISMISSED, &dismissal(kind, id), &true).await
}

/// Takes back a dismissal: a record the person creates again with the same id
/// is theirs from then on.
pub(crate) async fn undismiss(db: &mut sqlx::SqliteConnection, kind: &str, id: &str) -> Result<()> {
    store::delete(db, DISMISSED, &dismissal(kind, id)).await
}

pub(crate) fn rule_id(rule: &w::Rule) -> Result<String> {
    store::fingerprint(&(
        &rule.receiver,
        &rule.operation,
        &rule.pattern,
        &rule.arguments_json,
    ))
}

/// Stage external settings data off the actor. Once the actor publishes it,
/// it sends the old key or path to retire. Dropping the sender discards the
/// staged data, including when shutdown interrupts a blocking OS operation.
pub(crate) async fn staged<T: Send + 'static, R, D: FnOnce(String)>(
    prepare: impl FnOnce() -> Result<(T, Option<String>, D)> + Send + 'static,
    publish: impl AsyncFnOnce(T, tokio::sync::oneshot::Sender<Option<String>>) -> Result<R>,
) -> Result<R> {
    let (ready, prepared) = tokio::sync::oneshot::channel();
    let (accept, accepted) = tokio::sync::oneshot::channel();
    let worker = tokio::task::spawn_blocking(move || match prepare() {
        Ok((value, staged, discard)) => {
            let _closed = ready.send(Ok(value));
            if let Some(retired) = accepted.blocking_recv().unwrap_or(staged) {
                discard(retired);
            }
        }
        Err(error) => {
            let _closed = ready.send(Err(error));
        }
    });
    let result = match prepared.await? {
        Ok(value) => publish(value, accept).await,
        Err(error) => Err(error),
    };
    worker.await?;
    result
}

/// Stores `value` as the record `kind`/`id`, replacing what was there.
pub(crate) async fn save<T: Serialize + Sync>(
    db: &SqlitePool,
    kind: &str,
    id: &str,
    value: T,
) -> Result<T> {
    let mut db = db.acquire().await?;
    store::put(&mut db, kind, id, &value).await?;
    Ok(value)
}

/// Stores a setting with the next settings revision.
pub(crate) async fn save_setting<T: store::Setting>(db: &SqlitePool, mut value: T) -> Result<T> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    store::put_setting(&mut tx, &mut value).await?;
    // A bundled companion saved again with its own id is the person's own.
    if T::KIND == "companion" {
        undismiss(&mut tx, T::KIND, value.id()).await?;
    }
    tx.commit().await?;
    Ok(value)
}

pub(super) async fn validate_delete(
    actor: &Actor,
    db: &mut sqlx::SqliteConnection,
    kind: &str,
    id: &str,
) -> Result<()> {
    if kind == "companion" && actor.conversations.turns.contains_key(id) {
        return Err(crate::error::reject(ene_rpc::ErrorReason::CompanionTalking));
    }
    if kind == "companion"
        && actor
            .work
            .values()
            .any(|work| work.session.companion_id == id)
    {
        return Err(crate::error::reject(ene_rpc::ErrorReason::CompanionWorking));
    }
    if kind == "plugin" {
        sqlx::query("INSERT INTO records(kind,id,revision,body) VALUES('removed_bundle',?,1,'true') ON CONFLICT(kind,id) DO NOTHING")
                .bind(id).execute(&mut *db).await?;
        sqlx::query("DELETE FROM records WHERE kind='user_plugin_release' AND id=?")
            .bind(id)
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

/// Removes everything a companion alone owns: its conversation, summaries,
/// private memories, mind, skills, schedules, work and activation. Facts it
/// shared with every companion and the audit log stay.
pub(super) async fn forget_companion(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
) -> Result<()> {
    for statement in [
        "DELETE FROM conversation_messages WHERE companion_id=?1",
        "DELETE FROM conversation_summaries WHERE companion_id=?1",
        "DELETE FROM conversation_injections WHERE companion_id=?1",
        "DELETE FROM memory_embeddings WHERE memory_id IN \
         (SELECT id FROM memories WHERE companion_id=?1 AND shared=0)",
        "DELETE FROM memories WHERE companion_id=?1 AND shared=0",
        "DELETE FROM skills WHERE companion_id=?1",
        "DELETE FROM reflection_checkpoints WHERE companion_id=?1",
        "DELETE FROM schedule_deliveries WHERE schedule_id IN \
         (SELECT id FROM schedules WHERE companion_id=?1)",
        "DELETE FROM schedules WHERE companion_id=?1",
        "DELETE FROM records WHERE kind IN ('activation','mind','watch') AND id=?1",
        "DELETE FROM records WHERE kind='work' AND json_extract(body,'$.companionId')=?1",
    ] {
        sqlx::query(statement).bind(id).execute(&mut **tx).await?;
    }
    Ok(())
}

pub(super) async fn retire_connection(
    db: &mut sqlx::SqliteConnection,
    kind: &str,
    id: &str,
) -> Result<Option<String>> {
    if kind != "connection" {
        return Ok(None);
    }
    sqlx::query("DELETE FROM records WHERE kind='probe' AND id=?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    Ok(sqlx::query_scalar::<_, String>(
        "DELETE FROM credentials WHERE connection_id=? RETURNING slot",
    )
    .bind(id)
    .fetch_optional(db)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn configuration_save_waits_for_a_concurrent_plugin_write() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = store::open(state.path()).await?;
        let mut writer = db.begin().await?;
        store::put(&mut writer, "plugin_state", "fixture:key", &true).await?;

        let save_settings = save(&db, "character", "fixture", true);
        tokio::pin!(save_settings);
        let first = tokio::time::timeout(Duration::from_millis(150), &mut save_settings).await;
        writer.commit().await?;
        let saved = match first {
            Ok(result) => result?,
            Err(_) => save_settings.await?,
        };
        assert!(saved);
        Ok(())
    }
}
