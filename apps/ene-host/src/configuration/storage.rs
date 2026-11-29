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

pub(crate) async fn save<T: Serialize + DeserializeOwned + Send + Sync + Unpin + 'static>(
    db: &SqlitePool,
    kind: &str,
    key: &w::Mutation,
    id: &str,
    hash: &str,
    value: T,
) -> Result<T> {
    let mut tx = db.begin().await?;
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
