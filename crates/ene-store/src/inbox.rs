//! A companion's inbox: one row per item its resident loop still has to
//! deliver, with the attempt count and the time the next attempt is due.

use crate::db::{CoreStore, Result, RowExt};
use ene_domain::id::CompanionId;
use rusqlite::params;

/// One item waiting in a companion's inbox.
#[derive(Clone, Debug, PartialEq)]
pub struct InboxRecord {
    /// The item's own id.
    pub id: String,
    /// The companion the item is for.
    pub companion_id: CompanionId,
    /// The kernel's kind word.
    pub kind: String,
    /// The item's payload.
    pub payload_json: String,
    /// When the item stops being deliverable, when set.
    pub ttl_at: Option<String>,
    /// How often delivery was attempted.
    pub attempts: u64,
    /// When the next attempt is due, when set.
    pub next_attempt_at: Option<String>,
    /// When the item was created.
    pub created_at: String,
}

/// The item one enqueue writes: its attempts and next attempt start empty.
#[derive(Clone, Debug)]
pub struct NewInboxItem {
    /// The item's own id.
    pub id: String,
    /// The companion the item is for.
    pub companion_id: CompanionId,
    /// The kernel's kind word.
    pub kind: String,
    /// The item's payload.
    pub payload_json: String,
    /// When the item stops being deliverable, when set.
    pub ttl_at: Option<String>,
}

/// Every column of one inbox row.
const INBOX_COLUMNS: &str = "id, companion_id, kind, payload_json, ttl_at, attempts,
    next_attempt_at, created_at";

/// One inbox row.
fn record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InboxRecord> {
    Ok(InboxRecord {
        id: row.get("id")?,
        companion_id: CompanionId::from(row.get::<_, String>("companion_id")?),
        kind: row.get("kind")?,
        payload_json: row.get("payload_json")?,
        ttl_at: row.text("ttl_at")?,
        attempts: row.count("attempts")?,
        next_attempt_at: row.text("next_attempt_at")?,
        created_at: row.get("created_at")?,
    })
}

impl CoreStore {
    /// Enqueues one inbox item; an item with the same id is not duplicated.
    pub async fn enqueue_inbox_item(&self, item: &NewInboxItem, now: &str) -> Result<()> {
        let item = item.clone();
        let now = now.to_owned();
        self.write(move |connection| {
            connection.execute(
                "INSERT INTO inbox (id, companion_id, kind, payload_json, ttl_at, attempts,
                     next_attempt_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, NULL, ?6)
                 ON CONFLICT (id) DO NOTHING",
                params![
                    item.id,
                    item.companion_id.as_str(),
                    item.kind,
                    item.payload_json,
                    item.ttl_at,
                    now,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Every inbox item of one companion, oldest first.
    pub async fn list_inbox(&self, companion_id: &CompanionId) -> Result<Vec<InboxRecord>> {
        let companion = companion_id.clone();
        self.read(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {INBOX_COLUMNS} FROM inbox WHERE companion_id = ?1 ORDER BY created_at"
            ))?;
            let rows = statement
                .query_map(params![companion.as_str()], record_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// Counts one attempt and holds the item back until `next_attempt_at`, so a
    /// delivery that never started is tried again instead of being lost.
    pub async fn defer_inbox_item(&self, id: &str, next_attempt_at: &str) -> Result<()> {
        let id = id.to_owned();
        let next_attempt_at = next_attempt_at.to_owned();
        self.write(move |connection| {
            connection.execute(
                "UPDATE inbox SET attempts = attempts + 1, next_attempt_at = ?2 WHERE id = ?1",
                params![id, next_attempt_at],
            )?;
            Ok(())
        })
        .await
    }

    /// Deletes an inbox item; deleting one that is gone succeeds.
    pub async fn delete_inbox_item(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.write(move |connection| {
            connection.execute("DELETE FROM inbox WHERE id = ?1", params![id])?;
            Ok(())
        })
        .await
    }
}
