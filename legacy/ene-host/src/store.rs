//! The database: the records the host keeps whole, the audit log, and what erasing
//! takes with it.

use crate::error::{Reason, reject};
use anyhow::Result;
pub(crate) use ene_core::digest::fingerprint;
use ene_rpc::{
    self as w, AuditEntry,
    audit_entry::{Decision, Source},
};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::{
    FromRow, Sqlite, SqliteConnection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
    types::Json,
};
use std::{path::Path, time::Duration};

/// How long audit rows are kept.
const AUDIT_TTL_SECONDS: i64 = 90 * 24 * 3600;

/// How often an erasure checkpoint is retried before the host reports it.
const ERASURE_ATTEMPTS: u32 = 5;

/// The id of a record the host has only one of.
const ONLY: &str = "host";

pub(crate) async fn open(directory: &Path) -> Result<SqlitePool> {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(directory.join("ene.sqlite"))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .pragma("secure_delete", "ON")
            .busy_timeout(Duration::from_secs(5)),
    )
    .await?;
    sqlx::migrate!().run(&pool).await?;
    Ok(pool)
}

/// Truncates the WAL so erased rows leave the filesystem too.
///
/// A checkpoint can fail while another connection still holds a read frame, so
/// the erasure is retried rather than dropped: a silent failure would leave the
/// erased text on disk indefinitely.
pub(crate) async fn flush_erasure(db: &SqlitePool) -> Result<()> {
    let mut error = anyhow::anyhow!("checkpoint never ran");
    for attempt in 0..ERASURE_ATTEMPTS {
        error = match sqlx::query_scalar::<_, i64>("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(db)
            .await
        {
            Ok(0) => return Ok(()),
            Ok(busy) => anyhow::anyhow!("checkpoint still busy ({busy})"),
            Err(error) => error.into(),
        };
        tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
    }
    tracing::warn!(%error, "erased data is still in the write-ahead log");
    Err(error.context("could not flush erased data"))
}

/// A value the host keeps whole as JSON, one row per id.
pub(crate) trait Record:
    Serialize + DeserializeOwned + Send + Sync + Unpin + 'static
{
    const KIND: &'static str;
}

pub(crate) async fn get<T: Record>(db: &mut SqliteConnection, id: &str) -> Result<Option<T>> {
    Ok(
        sqlx::query_scalar::<Sqlite, Json<T>>("SELECT body FROM records WHERE kind=? AND id=?")
            .bind(T::KIND)
            .bind(id)
            .fetch_optional(db)
            .await?
            .map(|row| row.0),
    )
}

pub(crate) async fn list<T: Record>(db: &mut SqliteConnection) -> Result<Vec<T>> {
    Ok(
        sqlx::query_scalar::<Sqlite, Json<T>>("SELECT body FROM records WHERE kind=? ORDER BY id")
            .bind(T::KIND)
            .fetch_all(db)
            .await?
            .into_iter()
            .map(|row| row.0)
            .collect(),
    )
}

/// The ids stored for this kind, in id order.
pub(crate) async fn ids<T: Record>(db: &mut SqliteConnection) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM records WHERE kind=? ORDER BY id")
            .bind(T::KIND)
            .fetch_all(db)
            .await?,
    )
}

/// Writes `value`, replacing whatever was stored; the record's revision
/// counts its writes.
pub(crate) async fn put<T: Record>(db: &mut SqliteConnection, id: &str, value: &T) -> Result<()> {
    sqlx::query(
        "INSERT INTO records(kind,id,revision,body) VALUES(?,?,1,?)
         ON CONFLICT(kind,id) DO UPDATE SET revision=revision+1,body=excluded.body",
    )
    .bind(T::KIND)
    .bind(id)
    .bind(Json(value))
    .execute(db)
    .await?;
    Ok(())
}

/// Removes a record; removing one that is gone already succeeds.
pub(crate) async fn delete<T: Record>(db: &mut SqliteConnection, id: &str) -> Result<()> {
    forget::<T>(db, Some(id)).await
}

/// Removes one record of this kind, or every one.
///
/// A record is keyed by what it belongs to, so a module that forgets one
/// companion, or all of them, forgets its records the way it forgets its rows.
pub(crate) async fn forget<T: Record>(db: &mut SqliteConnection, id: Option<&str>) -> Result<()> {
    sqlx::query("DELETE FROM records WHERE kind=? AND (?2 IS NULL OR id=?2)")
        .bind(T::KIND)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// A record a person edits: a write based on another revision than the stored
/// one is refused.
pub(crate) trait Setting: Record {
    fn id(&self) -> &str;
    fn revision(&mut self) -> &mut i64;
}

/// Saves one setting in a transaction of its own.
pub(crate) async fn save_setting<T: Setting>(db: &SqlitePool, value: &mut T) -> Result<()> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    put_setting(&mut tx, value).await?;
    tx.commit().await?;
    Ok(())
}

/// Writes a setting with the next settings revision, replacing what was
/// stored. A write based on another revision than the stored one (0 for a new
/// record) is refused, so two editors never silently undo each other.
pub(crate) async fn put_setting<T: Setting>(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    value: &mut T,
) -> Result<()> {
    let stored: Option<i64> =
        sqlx::query_scalar("SELECT revision FROM records WHERE kind=? AND id=?")
            .bind(T::KIND)
            .bind(value.id())
            .fetch_optional(&mut **tx)
            .await?;
    if stored.unwrap_or(0) != *value.revision() {
        return Err(reject(Reason::ChangedElsewhere));
    }
    let revision: i64 = sqlx::query_scalar(
        "UPDATE settings_revision SET revision=revision+1 WHERE id=1 RETURNING revision",
    )
    .fetch_one(&mut **tx)
    .await?;
    *value.revision() = revision;
    sqlx::query(
        "INSERT INTO records(kind,id,revision,body) VALUES(?,?,?,?)
         ON CONFLICT(kind,id) DO UPDATE SET revision=excluded.revision,body=excluded.body",
    )
    .bind(T::KIND)
    .bind(value.id())
    .bind(revision)
    .bind(Json(&*value))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The one policy record, which every approval decision reads.
pub(crate) async fn policy(db: &mut SqliteConnection) -> Result<w::Policy> {
    Ok(get::<w::Policy>(db, ONLY).await?.unwrap_or_default())
}

/// The one record of the models the host assigns, which every role is read
/// from.
pub(crate) async fn assignments(db: &mut SqliteConnection) -> Result<w::Assignments> {
    Ok(get::<w::Assignments>(db, ONLY).await?.unwrap_or_default())
}

impl Record for w::Companion {
    const KIND: &'static str = "companion";
}

impl Record for w::Connection {
    const KIND: &'static str = "connection";
}

impl Record for w::Rule {
    const KIND: &'static str = "rule";
}

impl Record for w::Policy {
    const KIND: &'static str = "policy";
}

impl Record for w::Assignments {
    const KIND: &'static str = "assignments";
}

impl Record for w::Mind {
    const KIND: &'static str = "mind";
}

impl Record for w::Activation {
    const KIND: &'static str = "activation";
}

impl Record for w::ConnectionCheck {
    const KIND: &'static str = "check";
}

impl Setting for w::Companion {
    fn id(&self) -> &str {
        &self.id
    }

    fn revision(&mut self) -> &mut i64 {
        &mut self.revision
    }
}

impl Setting for w::Connection {
    fn id(&self) -> &str {
        &self.id
    }

    fn revision(&mut self) -> &mut i64 {
        &mut self.revision
    }
}

impl Setting for w::Rule {
    fn id(&self) -> &str {
        &self.id
    }

    fn revision(&mut self) -> &mut i64 {
        &mut self.revision
    }
}

impl Setting for w::Policy {
    /// One policy belongs to the host, not to a companion.
    fn id(&self) -> &str {
        ONLY
    }

    fn revision(&mut self) -> &mut i64 {
        &mut self.revision
    }
}

impl Setting for w::Assignments {
    /// One set of assignments belongs to the host, not to a companion.
    fn id(&self) -> &str {
        ONLY
    }

    fn revision(&mut self) -> &mut i64 {
        &mut self.revision
    }
}

#[derive(FromRow)]
struct AuditRow {
    position: i64,
    time: i64,
    operation: String,
    decision: i32,
    source: i32,
}

pub(crate) async fn audit_history(
    db: &SqlitePool,
    before: u64,
    limit: u32,
) -> Result<Vec<AuditEntry>> {
    let before = if before == 0 {
        i64::MAX
    } else {
        i64::try_from(before)?
    };
    Ok(sqlx::query_as::<_, AuditRow>(
        "SELECT position,time,operation,decision,source FROM audit WHERE position<? ORDER BY position DESC LIMIT ?",
    )
    .bind(before)
    .bind(limit.clamp(1, 100))
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| AuditEntry {
        position: row.position.cast_unsigned(),
        time: row.time,
        operation: row.operation,
        decision: row.decision.into(),
        source: row.source.into(),
        ..Default::default()
    })
    .collect())
}

pub(crate) async fn audit(
    db: &mut SqliteConnection,
    operation: &str,
    decision: Decision,
    source: Source,
) -> Result<()> {
    sqlx::query("INSERT INTO audit(time,operation,decision,source) VALUES(unixepoch(),?,?,?)")
        .bind(operation)
        .bind(decision as i32)
        .bind(source as i32)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM audit WHERE time < unixepoch()-? OR position <= (SELECT max(position)-10000 FROM audit)")
        .bind(AUDIT_TTL_SECONDS)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestActor;

    #[tokio::test]
    async fn a_write_waits_for_a_concurrent_one() -> Result<()> {
        let actor = TestActor::new().await?;
        let db = &actor.db;
        let mut writer = db.begin().await?;
        put(&mut writer, "first", &w::Rule::default()).await?;
        let second = async {
            let mut db = db.acquire().await?;
            put(&mut db, "second", &w::Rule::default()).await
        };
        let commit = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok(writer.commit().await?)
        };
        tokio::try_join!(second, commit)?;
        assert_eq!(ids::<w::Rule>(&mut *db.acquire().await?).await?.len(), 2);
        Ok(())
    }
}
