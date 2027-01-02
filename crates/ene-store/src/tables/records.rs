//! Whole JSON values kept one row per kind and id, each with the revision an
//! optimistic write must base on. The store does not know what a kind means.

use crate::db::{CoreStore, Result, RowExt, StoreError, db_int, json_column, optional_query};
use rusqlite::{Connection, params};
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

/// Every column of one record row.
const RECORD_COLUMNS: &str = "id, revision, body_json";

/// One record row, read straight into its value.
fn record_from_row<T: DeserializeOwned>(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<VersionedRecord<T>> {
    Ok(VersionedRecord {
        id: row.get("id")?,
        revision: row.count("revision")?,
        value: json_column(row, "body_json")?,
    })
}

impl CoreStore {
    /// The record stored under `kind`/`id`, when present.
    pub async fn get_record<T: DeserializeOwned + Send + 'static>(
        &self,
        kind: &str,
        id: &str,
    ) -> Result<Option<VersionedRecord<T>>> {
        let kind = kind.to_owned();
        let id = id.to_owned();
        self.read(move |connection| {
            optional_query(
                connection,
                &format!("SELECT {RECORD_COLUMNS} FROM records WHERE kind = ?1 AND id = ?2"),
                params![kind, id],
                record_from_row,
            )
        })
        .await
    }

    /// Every record of `kind`, in id order.
    pub async fn list_records<T: DeserializeOwned + Send + 'static>(
        &self,
        kind: &str,
    ) -> Result<Vec<VersionedRecord<T>>> {
        let kind = kind.to_owned();
        self.read(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {RECORD_COLUMNS} FROM records WHERE kind = ?1 ORDER BY id"
            ))?;
            let rows = statement
                .query_map(params![kind], record_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// Writes `value` under `kind`/`id` based on `expected_revision` and returns
    /// the new revision.
    ///
    /// An expectation of 0 inserts a new record at revision 1 and fails with
    /// [`StoreError::RevisionMismatch`] when the record already exists. Any other
    /// expectation updates only the row still at that revision, incrementing it;
    /// a moved or missing row is a [`StoreError::RevisionMismatch`] too, so two
    /// editors never silently undo each other.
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
        self.write_tx(move |tx| write_record(tx, &kind, &id, expected_revision, &body_json, &now))
            .await
    }

    /// Replaces the records of one kind in a single immediate transaction.
    ///
    /// Every entry names the revision it bases on (0 creates). One stale entry
    /// fails with [`StoreError::RevisionMismatch`] and rolls everything back. The
    /// records of the kind no entry names are then deleted, but only the ones
    /// `delete_unnamed` allows: the caller names just the records it manages, so a
    /// row it cannot name — another scope's override, say — is kept instead of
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
        self.write_tx(move |tx| {
            for (id, expected, body) in &bodies {
                write_record(tx, &kind, id, *expected, body, &now)?;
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

/// The revision a record is stored at now, when it exists.
fn stored_revision(connection: &Connection, kind: &str, id: &str) -> Result<Option<u64>> {
    optional_query(
        connection,
        "SELECT revision FROM records WHERE kind = ?1 AND id = ?2",
        params![kind, id],
        |row| row.count("revision"),
    )
}
