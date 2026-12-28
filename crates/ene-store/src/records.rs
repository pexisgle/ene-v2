//! Whole JSON values kept one row per kind and id, each with the revision an
//! optimistic write must base on. The store does not know what a kind means.

use crate::db::{CoreStore, Result, StoreError, db_int, other};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::SqlitePool;

/// A stored value with the revision it was read at.
#[derive(Clone, Debug, PartialEq)]
pub struct VersionedRecord<T> {
    /// The id the value is stored under.
    pub id: String,
    /// The revision the value was read at; the next write must base on it.
    pub revision: u64,
    /// The value itself.
    pub value: T,
}

#[derive(sqlx::FromRow)]
struct RecordRow {
    id: String,
    revision: u64,
    body_json: String,
}

impl CoreStore {
    /// The record stored under `kind`/`id`, when present.
    pub async fn get_record<T: DeserializeOwned>(
        &self,
        kind: &str,
        id: &str,
    ) -> Result<Option<VersionedRecord<T>>> {
        let row = sqlx::query_as::<_, RecordRow>(
            "SELECT id, revision, body_json FROM records WHERE kind = ?1 AND id = ?2",
        )
        .bind(kind)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(decode_record).transpose()
    }

    /// Every record of `kind`, in id order.
    pub async fn list_records<T: DeserializeOwned>(
        &self,
        kind: &str,
    ) -> Result<Vec<VersionedRecord<T>>> {
        let rows = sqlx::query_as::<_, RecordRow>(
            "SELECT id, revision, body_json FROM records WHERE kind = ?1 ORDER BY id",
        )
        .bind(kind)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(decode_record).collect()
    }

    /// Writes `value` under `kind`/`id` based on `expected_revision` and
    /// returns the new revision.
    ///
    /// An expectation of 0 inserts a new record at revision 1 and fails with
    /// [`StoreError::RevisionMismatch`] when the record already exists. Any
    /// other expectation updates only the row still at that revision,
    /// incrementing it; a moved or missing row is a
    /// [`StoreError::RevisionMismatch`] too, so two editors never silently
    /// undo each other.
    pub async fn put_record<T: Serialize + Sync>(
        &self,
        kind: &str,
        id: &str,
        expected_revision: u64,
        value: &T,
        now: &str,
    ) -> Result<u64> {
        let body_json = serde_json::to_string(value)?;
        if expected_revision == 0 {
            let inserted = sqlx::query(
                "INSERT INTO records (kind, id, revision, body_json, updated_at)
                 VALUES (?1, ?2, 1, ?3, ?4)
                 ON CONFLICT (kind, id) DO NOTHING",
            )
            .bind(kind)
            .bind(id)
            .bind(&body_json)
            .bind(now)
            .execute(&self.pool)
            .await?;
            if inserted.rows_affected() == 1 {
                return Ok(1);
            }
            let actual = stored_revision(&self.pool, kind, id).await?;
            return Err(StoreError::RevisionMismatch {
                expected: 0,
                actual,
            });
        }
        let updated = sqlx::query(
            "UPDATE records SET revision = revision + 1, body_json = ?3, updated_at = ?4
             WHERE kind = ?1 AND id = ?2 AND revision = ?5",
        )
        .bind(kind)
        .bind(id)
        .bind(&body_json)
        .bind(now)
        .bind(db_int(expected_revision, "revision")?)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 1 {
            return Ok(expected_revision + 1);
        }
        let actual = stored_revision(&self.pool, kind, id).await?;
        Err(StoreError::RevisionMismatch {
            expected: expected_revision,
            actual,
        })
    }

    /// Removes a record; removing one that is already gone succeeds.
    pub async fn delete_record(&self, kind: &str, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM records WHERE kind = ?1 AND id = ?2")
            .bind(kind)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// The revision a row is stored at now, when it exists.
async fn stored_revision(pool: &SqlitePool, kind: &str, id: &str) -> Result<Option<u64>> {
    Ok(
        sqlx::query_scalar::<_, u64>("SELECT revision FROM records WHERE kind = ?1 AND id = ?2")
            .bind(kind)
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

fn decode_record<T: DeserializeOwned>(row: RecordRow) -> Result<VersionedRecord<T>> {
    Ok(VersionedRecord {
        id: row.id,
        revision: row.revision,
        value: serde_json::from_str(&row.body_json).map_err(other)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct Prefs {
        volume: u32,
    }

    #[tokio::test]
    async fn a_record_roundtrips_and_counts_its_writes() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let first = store
            .put_record(
                "prefs",
                "ene",
                0,
                &Prefs { volume: 3 },
                "2026-01-01T00:00:00Z",
            )
            .await?;
        assert_eq!(first, 1);
        let second = store
            .put_record(
                "prefs",
                "ene",
                first,
                &Prefs { volume: 4 },
                "2026-01-01T00:00:01Z",
            )
            .await?;
        assert_eq!(second, 2);
        let stored = store
            .get_record::<Prefs>("prefs", "ene")
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("record missing")))?;
        assert_eq!(stored.revision, 2);
        assert_eq!(stored.value, Prefs { volume: 4 });
        assert_eq!(store.list_records::<Prefs>("prefs").await?.len(), 1);
        assert_eq!(store.list_records::<Prefs>("other").await?.len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_write_based_on_a_moved_revision_is_refused() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store
            .put_record(
                "prefs",
                "ene",
                0,
                &Prefs { volume: 3 },
                "2026-01-01T00:00:00Z",
            )
            .await?;
        // A second create over an existing record is a mismatch, not an upset.
        let clash = store
            .put_record(
                "prefs",
                "ene",
                0,
                &Prefs { volume: 9 },
                "2026-01-01T00:00:00Z",
            )
            .await;
        assert!(matches!(
            clash,
            Err(StoreError::RevisionMismatch {
                expected: 0,
                actual: Some(1)
            })
        ));
        // A write based on a stale revision is refused and changes nothing.
        let stale = store
            .put_record(
                "prefs",
                "ene",
                7,
                &Prefs { volume: 9 },
                "2026-01-01T00:00:00Z",
            )
            .await;
        assert!(matches!(
            stale,
            Err(StoreError::RevisionMismatch {
                expected: 7,
                actual: Some(1)
            })
        ));
        // A write based on a revision of a missing row reports no actual one.
        let gone = store
            .put_record(
                "prefs",
                "ghost",
                3,
                &Prefs { volume: 9 },
                "2026-01-01T00:00:00Z",
            )
            .await;
        assert!(matches!(
            gone,
            Err(StoreError::RevisionMismatch {
                expected: 3,
                actual: None
            })
        ));
        let stored = store
            .get_record::<Prefs>("prefs", "ene")
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("record missing")))?;
        assert_eq!(stored.value, Prefs { volume: 3 });
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_record_is_idempotent() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store
            .put_record(
                "prefs",
                "ene",
                0,
                &Prefs { volume: 3 },
                "2026-01-01T00:00:00Z",
            )
            .await?;
        store.delete_record("prefs", "ene").await?;
        store.delete_record("prefs", "ene").await?;
        assert!(store.get_record::<Prefs>("prefs", "ene").await?.is_none());
        Ok(())
    }
}
