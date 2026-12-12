use anyhow::Result;
pub(crate) use ene_core::digest::fingerprint;
use ene_rpc::AuditEntry;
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

/// Writes `value`, replacing whatever was stored; the record's revision
/// counts its writes.
pub(crate) async fn put<T: Serialize + Sync>(
    db: &mut SqliteConnection,
    kind: &str,
    id: &str,
    value: &T,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO records(kind,id,revision,body) VALUES(?,?,1,?)
         ON CONFLICT(kind,id) DO UPDATE SET revision=revision+1,body=excluded.body",
    )
    .bind(kind)
    .bind(id)
    .bind(Json(value))
    .execute(db)
    .await?;
    Ok(())
}

pub(crate) trait Setting: Serialize + Sync {
    const KIND: &'static str;
    fn id(&self) -> &str;
    fn revision(&self) -> i64;
    fn set_revision(&mut self, revision: i64);
}

macro_rules! setting {
    ($ty:ident, $kind:literal) => {
        impl Setting for ene_rpc::$ty {
            const KIND: &'static str = $kind;
            fn id(&self) -> &str {
                &self.id
            }
            fn revision(&self) -> i64 {
                self.revision
            }
            fn set_revision(&mut self, revision: i64) {
                self.revision = revision;
            }
        }
    };
}

setting!(Companion, "companion");
setting!(Connection, "connection");
setting!(Plugin, "plugin");
setting!(Rule, "rule");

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
    if stored.unwrap_or(0) != value.revision() {
        return Err(crate::error::conflict(
            "the setting changed since it was read",
        ));
    }
    let revision = sqlx::query_scalar(
        "UPDATE settings_revision SET revision=revision+1 WHERE id=1 RETURNING revision",
    )
    .fetch_one(&mut **tx)
    .await?;
    value.set_revision(revision);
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

/// Removes a record; removing one that is gone already succeeds.
pub(crate) async fn delete(db: &mut SqliteConnection, kind: &str, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM records WHERE kind=? AND id=?")
        .bind(kind)
        .bind(id)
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
    sqlx::query("DELETE FROM audit WHERE time < unixepoch()-? OR position <= (SELECT max(position)-10000 FROM audit)")
        .bind(AUDIT_TTL_SECONDS)
        .execute(db)
        .await?;
    Ok(())
}
