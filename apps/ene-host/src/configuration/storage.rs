use super::{Actor, Result, conflict, invalid, store, w};
use serde::Serialize;
use sqlx::SqlitePool;

pub(crate) fn identifier(value: &str) -> Result<&str> {
    ene_core::id::validate_id(value).map_err(|_| invalid("invalid identifier"))?;
    Ok(value)
}

pub(crate) fn rule_id(rule: &w::Rule) -> Result<String> {
    store::fingerprint(&(&rule.operation, &rule.pattern))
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
    tx.commit().await?;
    Ok(value)
}

pub(super) async fn validate_delete(
    actor: &Actor,
    db: &mut sqlx::SqliteConnection,
    kind: &str,
    id: &str,
) -> Result<()> {
    if kind == "character"
        && store::list::<w::Companion>(db, "companion")
            .await?
            .iter()
            .any(|value| value.character_id == id)
    {
        return Err(conflict("character is used by a companion"));
    }
    if kind == "companion" && actor.conversations.turns.contains_key(id) {
        return Err(conflict("companion has an active turn"));
    }
    if kind == "companion"
        && actor
            .work
            .values()
            .any(|work| work.session.companion_id == id)
    {
        return Err(conflict("companion has running work"));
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
