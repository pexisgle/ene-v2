use super::{Actor, Result, conflict, invalid, store, w};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::SqlitePool;

pub(crate) fn identifier(value: &str) -> Result<&str> {
    ene_domain::validate_id(value).map_err(|_| invalid("invalid identifier"))?;
    Ok(value)
}

/// The store identity of a rule saved without a digest. Receiver, effect and
/// pattern qualify it so rules differing only there do not overwrite each other,
/// and the leading `op:<operation>[@<receiver>]` stays readable to `Rule::matches`.
pub(super) fn rule_identity(rule: &w::Rule) -> String {
    let mut digest = format!("op:{}", rule.operation);
    if !rule.receiver.is_empty() {
        digest.push('@');
        digest.push_str(&rule.receiver);
    }
    let mut qualifiers = Vec::new();
    if !rule.effect.is_empty() {
        qualifiers.push(format!("effect={}", rule.effect));
    }
    if !rule.pattern.is_empty() {
        qualifiers.push(format!("pattern={}", rule.pattern));
    }
    if !qualifiers.is_empty() {
        digest.push('#');
        digest.push_str(&qualifiers.join(","));
    }
    digest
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

pub(crate) async fn save<T: Serialize + DeserializeOwned + Send + Sync + Unpin + 'static>(
    db: &SqlitePool,
    kind: &str,
    key: &w::Mutation,
    id: &str,
    hash: &str,
    value: T,
) -> Result<T> {
    // Reserve the writer before reading the receipt so a concurrent background
    // write cannot make this transaction's read snapshot unwriteable.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(replayed) = store::replay(&mut tx, &key.request_key, hash).await? {
        return Ok(replayed);
    }
    store::put(&mut tx, kind, id, key.revision, &value).await?;
    store::acknowledge(&mut tx, &key.request_key, hash, &value).await?;
    tx.commit().await?;
    Ok(value)
}

pub(super) async fn validate_delete(
    actor: &Actor,
    db: &mut sqlx::SqliteConnection,
    kind: &str,
    id: &str,
) -> Result<Option<String>> {
    if kind == "character"
        && store::list::<w::Companion>(db, "companion")
            .await?
            .iter()
            .any(|value| value.character_id == id)
    {
        return Err(conflict("character is used by a companion"));
    }
    if kind == "companion"
        && (actor.turns.contains_key(id)
            || actor
                .work
                .values()
                .any(|work| work.session.companion_id == id))
    {
        return Err(conflict("companion has an active turn"));
    }
    Ok(if kind == "plugin" {
        let plugin: Option<w::Plugin> = store::get(db, kind, id).await?;
        plugin.map(|plugin| plugin.path)
    } else {
        None
    })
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
        store::put(&mut writer, "plugin_state", "fixture:key", 0, &true).await?;

        let save_settings = async {
            let key = w::Mutation {
                request_key: "fixture-settings".into(),
                ..Default::default()
            };
            save(
                &db,
                "character",
                &key,
                "fixture",
                "fixture-fingerprint",
                true,
            )
            .await
        };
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
