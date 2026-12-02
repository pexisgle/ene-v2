use crate::error::{conflict, invalid};
use anyhow::{Context as _, Result};
pub(crate) use ene_core::policy::fingerprint;
use ene_rpc::{AuditEntry, Mutation};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::{
    FromRow, Sqlite, SqliteConnection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
    types::Json,
};
use std::{path::Path, time::Duration};

/// How long an acknowledged request may be replayed. The receipt is what makes
/// a retried mutation idempotent, so it outlives any plausible client retry.
const RECEIPT_TTL_SECONDS: i64 = 90 * 24 * 3600;

/// How often an erasure checkpoint is retried before the host reports it.
const ERASURE_ATTEMPTS: u32 = 5;

pub(crate) async fn open(directory: &Path) -> Result<SqlitePool> {
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(directory.join("ene-v2.sqlite"))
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

/// Starts the only write transaction the host opens.
///
/// `BEGIN IMMEDIATE` reserves the writer before the first read, so two writers
/// queue instead of one failing on a lock upgrade after it already decided
/// what to write. Every write path in the host goes through here.
pub(crate) async fn write_tx(db: &SqlitePool) -> Result<sqlx::Transaction<'static, Sqlite>> {
    Ok(db.begin_with("BEGIN IMMEDIATE").await?)
}

/// Truncates the WAL so erased rows leave the filesystem too.
///
/// A checkpoint can fail while another connection still holds a read frame, so
/// the erasure is retried rather than dropped: a silent failure would leave the
/// erased text on disk indefinitely.
pub(crate) async fn flush_erasure(db: &SqlitePool) -> Result<()> {
    let mut last = None;
    for attempt in 0..ERASURE_ATTEMPTS {
        match sqlx::query_scalar::<_, i64>("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(db)
            .await
        {
            Ok(0) => return Ok(()),
            Ok(busy) => last = Some(anyhow::anyhow!("checkpoint still busy ({busy})")),
            Err(error) => last = Some(error.into()),
        }
        tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
    }
    let error = last.context("could not flush erased data")?;
    tracing::warn!(%error, "erased data is still in the write-ahead log");
    Err(error.context("could not flush erased data"))
}

pub(crate) async fn get<T: DeserializeOwned + Send + Unpin + 'static>(
    db: &mut SqliteConnection,
    kind: &str,
    id: &str,
) -> Result<Option<T>> {
    Ok(
        sqlx::query_scalar::<Sqlite, Json<T>>("SELECT body FROM records WHERE kind=? AND id=?")
            .bind(kind)
            .bind(id)
            .fetch_optional(db)
            .await?
            .map(|row| row.0),
    )
}

pub(crate) async fn list<T: DeserializeOwned + Send + Unpin + 'static>(
    db: &mut SqliteConnection,
    kind: &str,
) -> Result<Vec<T>> {
    Ok(
        sqlx::query_scalar::<Sqlite, Json<T>>("SELECT body FROM records WHERE kind=? ORDER BY id")
            .bind(kind)
            .fetch_all(db)
            .await?
            .into_iter()
            .map(|row| row.0)
            .collect(),
    )
}

pub(crate) async fn put<T: Serialize + Sync>(
    db: &mut SqliteConnection,
    kind: &str,
    id: &str,
    expected: i64,
    value: &T,
) -> Result<()> {
    put_revision(db, kind, id, expected, expected + 1, value).await
}

pub(crate) trait Setting: Serialize + Sync {
    const KIND: &'static str;
    fn id(&self) -> &str;
    fn set_revision(&mut self, revision: i64);
}

macro_rules! setting {
    ($ty:ident, $kind:literal) => {
        impl Setting for ene_rpc::$ty {
            const KIND: &'static str = $kind;
            fn id(&self) -> &str {
                &self.id
            }
            fn set_revision(&mut self, revision: i64) {
                self.revision = revision;
            }
        }
    };
}

setting!(Character, "character");
setting!(Companion, "companion");
setting!(Connection, "connection");
setting!(Plugin, "plugin");
setting!(Rule, "rule");

pub(crate) async fn put_setting<T: Setting>(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    expected: i64,
    value: &mut T,
) -> Result<()> {
    let revision = sqlx::query_scalar(
        "UPDATE settings_revision SET revision=revision+1 WHERE id=1 RETURNING revision",
    )
    .fetch_one(&mut **tx)
    .await?;
    value.set_revision(revision);
    put_revision(tx, T::KIND, value.id(), expected, revision, value).await
}

async fn put_revision<T: Serialize + Sync>(
    db: &mut SqliteConnection,
    kind: &str,
    id: &str,
    expected: i64,
    revision: i64,
    value: &T,
) -> Result<()> {
    let changes = if expected == 0 {
        sqlx::query("INSERT OR IGNORE INTO records(kind,id,revision,body) VALUES(?,?,?,?)")
            .bind(kind)
            .bind(id)
            .bind(revision)
            .bind(Json(value))
            .execute(db)
            .await?
    } else {
        sqlx::query("UPDATE records SET body=?,revision=? WHERE kind=? AND id=? AND revision=?")
            .bind(Json(value))
            .bind(revision)
            .bind(kind)
            .bind(id)
            .bind(expected)
            .execute(db)
            .await?
    };
    if changes.rows_affected() == 0 {
        return Err(conflict("record changed since it was read"));
    }
    Ok(())
}

pub(crate) async fn delete(
    db: &mut SqliteConnection,
    kind: &str,
    id: &str,
    expected: i64,
) -> Result<()> {
    let result = sqlx::query("DELETE FROM records WHERE kind=? AND id=? AND revision=?")
        .bind(kind)
        .bind(id)
        .bind(expected)
        .execute(db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(conflict("record changed since it was read"));
    }
    Ok(())
}

pub(crate) fn key(mutation: Option<&Mutation>) -> Result<&Mutation> {
    mutation
        .filter(|value| {
            !value.request_key.is_empty()
                && value.request_key.len() <= 128
                && (0..i64::MAX).contains(&value.revision)
        })
        .ok_or_else(|| invalid("request key required"))
}

pub(crate) async fn replay<T: DeserializeOwned + Send + Unpin + 'static>(
    db: &mut SqliteConnection,
    key: &str,
    fingerprint: &str,
) -> Result<Option<T>> {
    let row = sqlx::query_as::<Sqlite, (Option<String>, Option<String>)>(
        "SELECT fingerprint, response FROM receipts WHERE key=?",
    )
    .bind(key)
    .fetch_optional(db)
    .await?;
    match row {
        Some((Some(hash), Some(value))) if hash == fingerprint => {
            Ok(Some(serde_json::from_str(&value)?))
        }
        Some(_) => Err(conflict("request key already used")),
        None => Ok(None),
    }
}

pub(crate) async fn acknowledge(
    db: &mut SqliteConnection,
    key: &str,
    fingerprint: &str,
    response: &(impl Serialize + Sync),
) -> Result<()> {
    sqlx::query(
        "INSERT INTO receipts(key,fingerprint,response,created) VALUES(?,?,?,unixepoch())
         ON CONFLICT(key) DO UPDATE SET fingerprint=excluded.fingerprint,
          response=excluded.response,created=excluded.created",
    )
    .bind(key)
    .bind(fingerprint)
    .bind(Json(response))
    .execute(&mut *db)
    .await?;
    // Acknowledged requests expire, but an erased key keeps refusing a replay.
    sqlx::query(
        "DELETE FROM receipts WHERE erased=0 AND created IS NOT NULL AND created < unixepoch()-?",
    )
    .bind(RECEIPT_TTL_SECONDS)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(FromRow)]
struct AuditRow {
    position: i64,
    time: i64,
    operation: String,
    decision: String,
    source: String,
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
        decision: row.decision,
        source: row.source,
        ..Default::default()
    })
    .collect())
}

pub(crate) async fn audit(
    db: &mut SqliteConnection,
    operation: &str,
    decision: &str,
    source: &str,
) -> Result<()> {
    sqlx::query("INSERT INTO audit(time,operation,decision,source) VALUES(unixepoch(),?,?,?)")
        .bind(operation)
        .bind(decision)
        .bind(source)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM audit WHERE time < unixepoch()-7776000 OR position <= (SELECT max(position)-10000 FROM audit)")
        .execute(db)
        .await?;
    Ok(())
}
