//! Whole JSON values kept one row per kind and id, each with the revision an
//! optimistic write must base on. The store does not know what a kind means.

use crate::db::{CoreStore, Result, RowExt, StoreError, db_int, optional_query};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};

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

/// One entry of [`CoreStore::replace_records`]: the id to write, the revision
/// the write bases on (0 creates) and the value to store.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordReplacement<T> {
    /// The id the value is stored under.
    pub id: String,
    /// The revision the value was read at; 0 means the record must not exist.
    pub expected_revision: u64,
    /// The value itself.
    pub value: T,
}

/// The stored shape of one record row.
struct RecordRow {
    id: String,
    revision: u64,
    body_json: String,
}

impl RecordRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            revision: row.count("revision")?,
            body_json: row.get("body_json")?,
        })
    }
}

impl CoreStore {
    /// The record stored under `kind`/`id`, when present.
    pub async fn get_record<T: DeserializeOwned>(
        &self,
        kind: &str,
        id: &str,
    ) -> Result<Option<VersionedRecord<T>>> {
        let kind = kind.to_owned();
        let id = id.to_owned();
        let row = self
            .read(move |connection| {
                optional_query(
                    connection,
                    "SELECT id, revision, body_json FROM records WHERE kind = ?1 AND id = ?2",
                    params![kind, id],
                    RecordRow::from_row,
                )
            })
            .await?;
        row.map(decode_record).transpose()
    }

    /// Every record of `kind`, in id order.
    pub async fn list_records<T: DeserializeOwned>(
        &self,
        kind: &str,
    ) -> Result<Vec<VersionedRecord<T>>> {
        let kind = kind.to_owned();
        let rows = self
            .read(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT id, revision, body_json FROM records WHERE kind = ?1 ORDER BY id",
                )?;
                let rows = statement
                    .query_map(params![kind], RecordRow::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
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
        let kind = kind.to_owned();
        let id = id.to_owned();
        let now = now.to_owned();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let revision = write_record(&tx, &kind, &id, expected_revision, &body_json, &now)?;
            tx.commit()?;
            Ok(revision)
        })
        .await
    }

    /// Replaces the records of one kind in a single immediate transaction.
    ///
    /// Every entry names the revision it bases on (0 creates). One stale entry
    /// fails with [`StoreError::RevisionMismatch`] and rolls everything back. The
    /// records of the kind no entry names are then deleted, but only the ones
    /// `delete_unnamed` allows: the caller names just the records it manages, so
    /// a row it cannot name — another scope's override, say — is kept instead of
    /// being lost as an edit nobody saw.
    pub async fn replace_records<T: Serialize + Sync>(
        &self,
        kind: &str,
        entries: Vec<RecordReplacement<T>>,
        now: &str,
        delete_unnamed: impl Fn(&str, &str) -> bool + Send + 'static,
    ) -> Result<()> {
        let bodies = entries
            .into_iter()
            .map(|entry| {
                Ok((
                    entry.id,
                    entry.expected_revision,
                    serde_json::to_string(&entry.value)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let kind = kind.to_owned();
        let now = now.to_owned();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (id, expected, body) in &bodies {
                write_record(&tx, &kind, id, *expected, body, &now)?;
            }
            let named: std::collections::BTreeSet<&str> =
                bodies.iter().map(|(id, _, _)| id.as_str()).collect();
            // The statement is dropped before the commit, which moves the
            // transaction.
            let stored = {
                let mut statement =
                    tx.prepare("SELECT id, body_json FROM records WHERE kind = ?1")?;
                statement
                    .query_map(params![kind], |row| {
                        Ok((
                            row.get::<_, String>("id")?,
                            row.get::<_, String>("body_json")?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (id, body) in stored {
                if !named.contains(id.as_str()) && delete_unnamed(&id, &body) {
                    tx.execute(
                        "DELETE FROM records WHERE kind = ?1 AND id = ?2",
                        params![kind, id],
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Removes a record; removing one that is already gone succeeds.
    pub async fn delete_record(&self, kind: &str, id: &str) -> Result<()> {
        let kind = kind.to_owned();
        let id = id.to_owned();
        self.write(move |connection| {
            connection.execute(
                "DELETE FROM records WHERE kind = ?1 AND id = ?2",
                params![kind, id],
            )?;
            Ok(())
        })
        .await
    }
}

/// Writes one record, either creating it or replacing the revision it is based
/// on, and returns the revision it now has.
fn write_record(
    connection: &Connection,
    kind: &str,
    id: &str,
    expected_revision: u64,
    body_json: &str,
    now: &str,
) -> Result<u64> {
    if expected_revision == 0 {
        let inserted = connection.execute(
            "INSERT INTO records (kind, id, revision, body_json, updated_at)
             VALUES (?1, ?2, 1, ?3, ?4)
             ON CONFLICT (kind, id) DO NOTHING",
            params![kind, id, body_json, now],
        )?;
        if inserted == 1 {
            return Ok(1);
        }
        return Err(StoreError::RevisionMismatch {
            expected: 0,
            actual: stored_revision(connection, kind, id)?,
        });
    }
    let updated = connection.execute(
        "UPDATE records SET revision = revision + 1, body_json = ?3, updated_at = ?4
         WHERE kind = ?1 AND id = ?2 AND revision = ?5",
        params![
            kind,
            id,
            body_json,
            now,
            db_int(expected_revision, "revision")?
        ],
    )?;
    if updated == 1 {
        return Ok(expected_revision + 1);
    }
    Err(StoreError::RevisionMismatch {
        expected: expected_revision,
        actual: stored_revision(connection, kind, id)?,
    })
}

/// The revision a row is stored at now, when it exists.
fn stored_revision(connection: &Connection, kind: &str, id: &str) -> Result<Option<u64>> {
    optional_query(
        connection,
        "SELECT revision FROM records WHERE kind = ?1 AND id = ?2",
        params![kind, id],
        |row| row.count("revision"),
    )
}

/// Reads one stored row into its value.
fn decode_record<T: DeserializeOwned>(row: RecordRow) -> Result<VersionedRecord<T>> {
    Ok(VersionedRecord {
        id: row.id,
        revision: row.revision,
        value: serde_json::from_str(&row.body_json)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::other;
    use serde::Deserialize;

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct Prefs {
        volume: u32,
    }

    const NOW: &str = "2026-01-01T00:00:00Z";

    #[tokio::test]
    async fn a_record_roundtrips_and_counts_its_writes() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let first = store
            .put_record("prefs", "ene", 0, &Prefs { volume: 3 }, NOW)
            .await?;
        assert_eq!(first, 1);
        let second = store
            .put_record("prefs", "ene", first, &Prefs { volume: 4 }, NOW)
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
            .put_record("prefs", "ene", 0, &Prefs { volume: 3 }, NOW)
            .await?;
        // A second create over an existing record is a mismatch, not an upset.
        let clash = store
            .put_record("prefs", "ene", 0, &Prefs { volume: 9 }, NOW)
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
            .put_record("prefs", "ene", 7, &Prefs { volume: 9 }, NOW)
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
            .put_record("prefs", "ghost", 3, &Prefs { volume: 9 }, NOW)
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
            .put_record("prefs", "ene", 0, &Prefs { volume: 3 }, NOW)
            .await?;
        store.delete_record("prefs", "ene").await?;
        store.delete_record("prefs", "ene").await?;
        assert!(store.get_record::<Prefs>("prefs", "ene").await?.is_none());
        Ok(())
    }

    fn replacement(id: &str, expected_revision: u64, volume: u32) -> RecordReplacement<Prefs> {
        RecordReplacement {
            id: id.to_owned(),
            expected_revision,
            value: Prefs { volume },
        }
    }

    #[tokio::test]
    async fn a_replace_with_one_stale_revision_changes_no_row() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store
            .put_record("prefs", "ene", 0, &Prefs { volume: 3 }, NOW)
            .await?;
        store
            .put_record("prefs", "mine", 0, &Prefs { volume: 5 }, NOW)
            .await?;
        let stale = store
            .replace_records(
                "prefs",
                vec![
                    replacement("ene", 1, 4),
                    replacement("mine", 7, 6),
                    replacement("new", 0, 9),
                ],
                NOW,
                |_, _| true,
            )
            .await;
        assert!(matches!(
            stale,
            Err(StoreError::RevisionMismatch {
                expected: 7,
                actual: Some(1)
            })
        ));
        // Nothing moved: not the stale row, not the good one, and the new row
        // was never written.
        for (id, volume) in [("ene", 3), ("mine", 5)] {
            let stored = store
                .get_record::<Prefs>("prefs", id)
                .await?
                .ok_or_else(|| other(anyhow::anyhow!("record missing")))?;
            assert_eq!(stored.revision, 1, "{id}");
            assert_eq!(stored.value, Prefs { volume }, "{id}");
        }
        assert!(store.get_record::<Prefs>("prefs", "new").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_good_replace_writes_bumps_and_deletes_only_what_the_filter_allows() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for (id, volume) in [("ene", 3), ("mine", 5), ("keep", 7)] {
            store
                .put_record("prefs", id, 0, &Prefs { volume }, NOW)
                .await?;
        }
        store
            .replace_records(
                "prefs",
                vec![replacement("ene", 1, 4), replacement("new", 0, 9)],
                NOW,
                // The caller manages every row but the one it cannot name.
                |id, _| id != "keep",
            )
            .await?;
        let written = store
            .get_record::<Prefs>("prefs", "ene")
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("record missing")))?;
        assert_eq!(written.revision, 2);
        assert_eq!(written.value, Prefs { volume: 4 });
        let created = store
            .get_record::<Prefs>("prefs", "new")
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("record missing")))?;
        assert_eq!(created.revision, 1);
        assert_eq!(created.value, Prefs { volume: 9 });
        assert!(
            store.get_record::<Prefs>("prefs", "mine").await?.is_none(),
            "an unnamed row the filter allows is deleted"
        );
        let kept = store
            .get_record::<Prefs>("prefs", "keep")
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("record missing")))?;
        assert_eq!(kept.revision, 1, "a row the filter refuses stays untouched");
        assert_eq!(kept.value, Prefs { volume: 7 });
        Ok(())
    }
}
