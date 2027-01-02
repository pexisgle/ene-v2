//! The companions table: who a companion is, where it is present, and what
//! deleting it takes with it.

use super::timeline::delete_messages;
use crate::db::{
    CoreStore, Result, RowExt, StoreError, db_int, json_column, optional_query, placeholders_from,
};
use ene_domain::id::{ClientId, CompanionId};
use ene_domain::types::Profile;
use rusqlite::{Connection, params, params_from_iter};

/// One companion as stored: its profile and its presence.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredCompanion {
    /// Which companion this is.
    pub id: CompanionId,
    /// The revision an optimistic write must base on.
    pub revision: u64,
    /// The SHA-256 of the avatar image, when it has one.
    pub avatar_sha256: Option<String>,
    /// Who the companion is, as its model is told.
    pub profile: Profile,
    /// The client currently holding the companion's presence, when any.
    pub presence_client_id: Option<ClientId>,
    /// Counts presence handoffs, so a stale holder can be told it lost.
    pub presence_epoch: u64,
    /// Whether the companion's presence was dismissed.
    pub dismissed: bool,
    /// When the companion stops being proactive, when set.
    pub quiet_until: Option<String>,
    /// When the companion was created.
    pub created_at: String,
    /// When the row was last written.
    pub updated_at: String,
}

/// What creating or re-profiling a companion writes. Presence is not part of
/// it; it has its own setter.
#[derive(Clone, Debug)]
pub struct NewCompanion {
    /// Which companion this is.
    pub id: CompanionId,
    /// The SHA-256 of the avatar image, when it has one.
    pub avatar_sha256: Option<String>,
    /// Who the companion is, as its model is told.
    pub profile: Profile,
}

/// Every column of one companion row.
const COMPANION_COLUMNS: &str = "id, revision, avatar_sha256, profile_json,
    presence_client_id, presence_epoch, dismissed, quiet_until, created_at, updated_at";

/// One companion row.
fn companion_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredCompanion> {
    Ok(StoredCompanion {
        id: CompanionId::from(row.get::<_, String>("id")?),
        revision: row.count("revision")?,
        avatar_sha256: row.text("avatar_sha256")?,
        profile: json_column(row, "profile_json")?,
        presence_client_id: row.text("presence_client_id")?.map(ClientId::from),
        presence_epoch: row.count("presence_epoch")?,
        dismissed: row.get("dismissed")?,
        quiet_until: row.text("quiet_until")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

impl CoreStore {
    /// The companion stored under `id`, when present.
    pub async fn get_companion(&self, id: &CompanionId) -> Result<Option<StoredCompanion>> {
        let id = id.clone();
        self.read(move |connection| {
            optional_query(
                connection,
                &format!("SELECT {COMPANION_COLUMNS} FROM companions WHERE id = ?1"),
                params![id.as_str()],
                companion_from_row,
            )
        })
        .await
    }

    /// Every companion, in id order.
    pub async fn list_companions(&self) -> Result<Vec<StoredCompanion>> {
        self.read(|connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {COMPANION_COLUMNS} FROM companions ORDER BY id"
            ))?;
            let rows = statement
                .query_map([], companion_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// Creates or re-profiles a companion based on `expected_revision` (0
    /// creates) and returns the new revision. A moved or existing row fails with
    /// [`StoreError::RevisionMismatch`], so two editors never silently undo each
    /// other.
    pub async fn put_companion(
        &self,
        expected_revision: u64,
        new: &NewCompanion,
        now: &str,
    ) -> Result<u64> {
        let profile_json = serde_json::to_string(&new.profile)?;
        let new = new.clone();
        let now = now.to_owned();
        self.write_tx(move |tx| write_companion(tx, expected_revision, &new, &profile_json, &now))
            .await
    }

    /// Moves the companion's presence to `client_id` (or to nowhere), sets
    /// `dismissed`, and increments `presence_epoch`, so a stale presence holder
    /// can be told it lost the companion. Returns the new epoch.
    pub async fn set_companion_presence(
        &self,
        companion_id: &CompanionId,
        client_id: Option<&ClientId>,
        dismissed: bool,
        now: &str,
    ) -> Result<u64> {
        let id = companion_id.clone();
        let client = client_id.map(|client| client.as_str().to_owned());
        let now = now.to_owned();
        // A commit that fails after `RETURNING` answered is only seen in a
        // transaction of its own.
        self.write_tx(move |tx| {
            optional_query(
                tx,
                "UPDATE companions SET presence_client_id = ?2, dismissed = ?3,
                   presence_epoch = presence_epoch + 1, updated_at = ?4
                 WHERE id = ?1 RETURNING presence_epoch",
                params![id.as_str(), client, dismissed, now],
                |row| row.count("presence_epoch"),
            )?
            .ok_or_else(|| StoreError::NotFound(format!("companion {}", id.as_str())))
        })
        .await
    }

    /// Sets when the companion stops being proactive, or clears it with `None`.
    pub async fn set_quiet_until(
        &self,
        companion_id: &CompanionId,
        quiet_until: Option<&str>,
        now: &str,
    ) -> Result<()> {
        let id = companion_id.clone();
        let quiet_until = quiet_until.map(str::to_owned);
        let now = now.to_owned();
        self.write(move |connection| {
            let updated = connection.execute(
                "UPDATE companions SET quiet_until = ?2, updated_at = ?3 WHERE id = ?1",
                params![id.as_str(), quiet_until, now],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound(format!("companion {}", id.as_str())));
            }
            Ok(())
        })
        .await
    }

    /// Deletes a companion and the messages only it witnessed.
    ///
    /// The companion's timeline rows, summary and turns go with the row through
    /// the foreign key cascades, and its inbox rows, conversation-class index
    /// rows and messages explicitly. A message no other companion's timeline
    /// references any more leaves the master log and the search index with it.
    /// When `delete_shared_messages` is set, the messages this companion authored
    /// additionally leave every other timeline and the master log; the companions
    /// whose timelines lose them have their stale summaries deleted, exactly as
    /// if their history had been erased.
    pub async fn delete_companion(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
        now: &str,
    ) -> Result<()> {
        let companion = companion_id.clone();
        let now = now.to_owned();
        self.write_tx(move |tx| {
            let id = companion.as_str();
            if delete_shared_messages {
                remove_authored_messages(tx, id, &now)?;
            }
            // A message only this companion witnessed goes with it.
            delete_messages(tx, EXCLUSIVE_MESSAGES, id)?;
            tx.execute("DELETE FROM companions WHERE id = ?1", params![id])?;
            // The inbox keeps a companion id without a foreign key.
            tx.execute("DELETE FROM inbox WHERE companion_id = ?1", params![id])?;
            crate::plugin::index::erase_conversation_rows(tx, Some(&companion))
        })
        .await?;
        self.vectors().forget(None);
        self.flush_erasure().await
    }
}

/// Writes one companion, either creating it at revision 1 or moving the revision
/// it is based on, and returns the revision it now has.
fn write_companion(
    connection: &Connection,
    expected_revision: u64,
    new: &NewCompanion,
    profile_json: &str,
    now: &str,
) -> Result<u64> {
    if expected_revision == 0 {
        let inserted = connection.execute(
            "INSERT INTO companions (id, revision, avatar_sha256, profile_json,
                 created_at, updated_at)
             VALUES (?1, 1, ?2, ?3, ?4, ?4)
             ON CONFLICT (id) DO NOTHING",
            params![new.id.as_str(), new.avatar_sha256, profile_json, now],
        )?;
        if inserted == 1 {
            return Ok(1);
        }
        return Err(StoreError::RevisionMismatch {
            expected: 0,
            actual: stored_revision(connection, new.id.as_str())?,
        });
    }
    let updated = connection.execute(
        "UPDATE companions SET revision = revision + 1, avatar_sha256 = ?2, profile_json = ?3,
           updated_at = ?4
         WHERE id = ?1 AND revision = ?5",
        params![
            new.id.as_str(),
            new.avatar_sha256,
            profile_json,
            now,
            db_int(expected_revision, "revision")?,
        ],
    )?;
    if updated == 1 {
        return Ok(expected_revision + 1);
    }
    Err(StoreError::RevisionMismatch {
        expected: expected_revision,
        actual: stored_revision(connection, new.id.as_str())?,
    })
}

/// The revision a companion is stored at now, when it exists.
fn stored_revision(connection: &Connection, id: &str) -> Result<Option<u64>> {
    optional_query(
        connection,
        "SELECT revision FROM companions WHERE id = ?1",
        params![id],
        |row| row.count("revision"),
    )
}

/// Removes the messages `author_id` authored from every timeline and the master
/// log, and deletes the stale summary of every other companion whose timeline
/// loses one.
fn remove_authored_messages(connection: &Connection, author_id: &str, now: &str) -> Result<()> {
    let affected: Vec<String> = {
        let mut statement = connection.prepare(
            "SELECT DISTINCT ct.companion_id FROM companion_timeline ct
             JOIN messages m ON m.id = ct.message_id
             WHERE m.companion_id = ?1 AND ct.companion_id <> ?1",
        )?;
        statement
            .query_map(params![author_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !affected.is_empty() {
        // The touch statement binds the moment at ?1, so its `IN` list starts at
        // ?2; the summaries statement numbers from ?1.
        let mut touched = vec![now.to_owned()];
        touched.extend(affected.iter().cloned());
        connection.execute(
            &format!(
                "UPDATE companions SET updated_at = ?1 WHERE id IN ({})",
                placeholders_from(2, affected.len())
            ),
            params_from_iter(touched),
        )?;
        connection.execute(
            &format!(
                "DELETE FROM companion_summaries WHERE companion_id IN ({})",
                placeholders_from(1, affected.len())
            ),
            params_from_iter(affected.iter()),
        )?;
    }
    delete_messages(
        connection,
        "SELECT id FROM messages WHERE companion_id = ?1",
        author_id,
    )
}

/// A message is exclusive to `?1` when that companion references it in its
/// timeline and no other companion does.
const EXCLUSIVE_MESSAGES: &str = "SELECT message_id FROM companion_timeline
    WHERE companion_id = ?1 AND message_id NOT IN (
        SELECT message_id FROM companion_timeline WHERE companion_id <> ?1
    )";
