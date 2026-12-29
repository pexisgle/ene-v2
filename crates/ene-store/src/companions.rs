//! The companions table: who a companion is, where it is present, and what
//! deleting it takes with it.

use crate::db::{CoreStore, Result, RowExt, StoreError, db_int, optional_query, other};
use ene_domain::id::{ClientId, CompanionId};
use ene_domain::types::Profile;
use rusqlite::{Connection, TransactionBehavior, params, params_from_iter};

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
    /// The voices the companion can speak with, as stored JSON.
    pub voices_json: String,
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
    /// The voices the companion can speak with, as stored JSON.
    pub voices_json: String,
}

/// The stored shape of one companion row.
struct CompanionRow {
    id: String,
    revision: u64,
    avatar_sha256: Option<String>,
    profile_json: String,
    voices_json: String,
    presence_client_id: Option<String>,
    presence_epoch: u64,
    dismissed: bool,
    quiet_until: Option<String>,
    created_at: String,
    updated_at: String,
}

impl CompanionRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            revision: row.count("revision")?,
            avatar_sha256: row.text("avatar_sha256")?,
            profile_json: row.get("profile_json")?,
            voices_json: row.get("voices_json")?,
            presence_client_id: row.text("presence_client_id")?,
            presence_epoch: row.count("presence_epoch")?,
            dismissed: row.get("dismissed")?,
            quiet_until: row.text("quiet_until")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }

    fn into_stored(self) -> Result<StoredCompanion> {
        Ok(StoredCompanion {
            id: CompanionId::from(self.id),
            revision: self.revision,
            avatar_sha256: self.avatar_sha256,
            profile: serde_json::from_str(&self.profile_json).map_err(other)?,
            voices_json: self.voices_json,
            presence_client_id: self.presence_client_id.map(ClientId::from),
            presence_epoch: self.presence_epoch,
            dismissed: self.dismissed,
            quiet_until: self.quiet_until,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

/// The columns of one companion row, in the order [`CompanionRow`] reads them.
const COMPANION_COLUMNS: &str = "id, revision, avatar_sha256, profile_json, voices_json,
    presence_client_id, presence_epoch, dismissed, quiet_until, created_at, updated_at";

impl CoreStore {
    /// The companion stored under `id`, when present.
    pub async fn get_companion(&self, id: &CompanionId) -> Result<Option<StoredCompanion>> {
        let id = id.clone();
        let row = self
            .read(move |connection| {
                let sql = format!("SELECT {COMPANION_COLUMNS} FROM companions WHERE id = ?1");
                optional_query(
                    connection,
                    &sql,
                    params![id.as_str()],
                    CompanionRow::from_row,
                )
            })
            .await?;
        row.map(CompanionRow::into_stored).transpose()
    }

    /// Every companion, in id order.
    pub async fn list_companions(&self) -> Result<Vec<StoredCompanion>> {
        let rows = self
            .read(|connection| {
                let sql = format!("SELECT {COMPANION_COLUMNS} FROM companions ORDER BY id");
                let mut statement = connection.prepare(&sql)?;
                let rows = statement
                    .query_map([], CompanionRow::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter().map(CompanionRow::into_stored).collect()
    }

    /// Creates or re-profiles a companion based on `expected_revision` (0
    /// creates) and returns the new revision. A moved or existing row fails
    /// with [`StoreError::RevisionMismatch`], so two editors never silently
    /// undo each other.
    pub async fn put_companion(
        &self,
        expected_revision: u64,
        new: &NewCompanion,
        now: &str,
    ) -> Result<u64> {
        let profile_json = serde_json::to_string(&new.profile)?;
        let new = new.clone();
        let now = now.to_owned();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let revision = write_companion(&tx, expected_revision, &new, &profile_json, &now)?;
            tx.commit()?;
            Ok(revision)
        })
        .await
    }

    /// Moves the companion's presence to `client_id` (or to nowhere), sets
    /// `dismissed`, and increments `presence_epoch`, so a stale presence
    /// holder can be told it lost the companion. Returns the new epoch.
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
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let epoch = optional_query(
                &tx,
                "UPDATE companions SET presence_client_id = ?2, dismissed = ?3,
                   presence_epoch = presence_epoch + 1, updated_at = ?4
                 WHERE id = ?1 RETURNING presence_epoch",
                params![id.as_str(), client, dismissed, now],
                |row| row.count("presence_epoch"),
            )?
            .ok_or_else(|| StoreError::NotFound(format!("companion {}", id.as_str())))?;
            tx.commit()?;
            Ok(epoch)
        })
        .await
    }

    /// Sets when the companion stops being proactive, or clears it with
    /// `None`.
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
    /// The companion's timeline rows, summary and turns go with the row
    /// through the foreign key cascades, and its work, confirmations, inbox
    /// rows and conversation-class index rows explicitly. A message no other
    /// companion's timeline references any more leaves the master log and the
    /// search index with it. When `delete_shared_messages` is set, the messages
    /// this companion authored additionally leave every other timeline and the
    /// master log; the companions whose timelines lose them have their stale
    /// summaries deleted, exactly as if their history had been erased.
    pub async fn delete_companion(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
        now: &str,
    ) -> Result<()> {
        let companion = companion_id.clone();
        let now = now.to_owned();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id = companion.as_str();
            if delete_shared_messages {
                remove_authored_messages(&tx, id, &now)?;
            }
            remove_exclusive_messages(&tx, id)?;
            tx.execute("DELETE FROM companions WHERE id = ?1", params![id])?;
            // These keep a companion id without a foreign key, so nothing else
            // removes them: a deleted companion must leave no work, confirmation
            // or inbox row behind.
            for table in ["work_sessions", "interactions", "inbox"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE companion_id = ?1"),
                    params![id],
                )?;
            }
            crate::plugin_index::erase_conversation_rows(&tx, Some(&companion))?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.vectors().clear();
        self.flush_erasure().await
    }
}

/// Writes one companion, either creating it at revision 1 or moving the
/// revision it is based on, and returns the revision it now has.
fn write_companion(
    connection: &Connection,
    expected_revision: u64,
    new: &NewCompanion,
    profile_json: &str,
    now: &str,
) -> Result<u64> {
    if expected_revision == 0 {
        let inserted = connection.execute(
            "INSERT INTO companions (id, revision, avatar_sha256, profile_json, voices_json,
                 created_at, updated_at)
             VALUES (?1, 1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (id) DO NOTHING",
            params![
                new.id.as_str(),
                new.avatar_sha256,
                profile_json,
                new.voices_json,
                now,
            ],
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
           voices_json = ?4, updated_at = ?5
         WHERE id = ?1 AND revision = ?6",
        params![
            new.id.as_str(),
            new.avatar_sha256,
            profile_json,
            new.voices_json,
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

/// Removes the messages `author_id` authored from every timeline and the
/// master log, and deletes the stale summary of every other companion whose
/// timeline loses one.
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
        // The touch statement already binds the moment at ?1, so its `IN` list
        // starts at ?2; the summaries statement numbers from ?1.
        let touch_list = crate::db::placeholders_from(2, affected.len());
        let summaries_list = crate::db::placeholders_from(1, affected.len());
        let mut touched: Vec<String> = Vec::with_capacity(affected.len() + 1);
        touched.push(now.to_owned());
        touched.extend(affected.iter().cloned());
        connection.execute(
            &format!("UPDATE companions SET updated_at = ?1 WHERE id IN ({touch_list})"),
            params_from_iter(touched),
        )?;
        connection.execute(
            &format!("DELETE FROM companion_summaries WHERE companion_id IN ({summaries_list})"),
            params_from_iter(affected.iter().cloned()),
        )?;
    }
    connection.execute(
        "DELETE FROM messages_fts
         WHERE message_id IN (SELECT id FROM messages WHERE companion_id = ?1)",
        params![author_id],
    )?;
    // The timeline rows go through the foreign key cascade.
    connection.execute(
        "DELETE FROM messages WHERE companion_id = ?1",
        params![author_id],
    )?;
    Ok(())
}

/// A message is exclusive to `?1` when that companion references it in its
/// timeline and no other companion does.
const EXCLUSIVE_MESSAGES: &str = "SELECT message_id FROM companion_timeline
    WHERE companion_id = ?1 AND message_id NOT IN (
        SELECT message_id FROM companion_timeline WHERE companion_id <> ?1
    )";

/// Removes the messages only `companion_id` witnessed from the master log
/// and the search index.
fn remove_exclusive_messages(connection: &Connection, companion_id: &str) -> Result<()> {
    connection.execute(
        &format!("DELETE FROM messages_fts WHERE message_id IN ({EXCLUSIVE_MESSAGES})"),
        params![companion_id],
    )?;
    connection.execute(
        &format!("DELETE FROM messages WHERE id IN ({EXCLUSIVE_MESSAGES})"),
        params![companion_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::{NewMessage, SummaryUpdate};
    use ene_domain::id::MessageId;
    use ene_domain::types::SpeakerKind;

    const NOW: &str = "2026-01-01T00:00:00Z";

    fn profile(name: &str) -> Profile {
        Profile {
            name: name.to_owned(),
            persona: String::new(),
            speech: String::new(),
            facets: Vec::new(),
            examples: Vec::new(),
            background: Vec::new(),
            expressions: Vec::new(),
        }
    }

    fn new_companion(id: &str) -> NewCompanion {
        NewCompanion {
            id: CompanionId::from(id),
            avatar_sha256: None,
            profile: profile(id),
            voices_json: "[]".to_owned(),
        }
    }

    /// Appends one message witnessed by the given companions.
    async fn say(
        store: &CoreStore,
        text: &str,
        witnesses: &[&str],
    ) -> Result<crate::timeline::StoredMessage> {
        let witnesses: Vec<CompanionId> = witnesses.iter().map(|w| CompanionId::from(*w)).collect();
        store
            .append_message(
                &NewMessage {
                    id: MessageId::new_uuid(),
                    speaker_kind: SpeakerKind::User,
                    companion_id: None,
                    speaker_name: "user".to_owned(),
                    turn_id: None,
                    origin_utterance_id: None,
                    origin_client_id: None,
                    input: None,
                    text: text.to_owned(),
                    attachments_json: "[]".to_owned(),
                    interrupted: false,
                    internal_tool_json: None,
                    created_at: NOW.to_owned(),
                },
                &witnesses,
            )
            .await
    }

    #[tokio::test]
    async fn a_companion_roundtrips_and_locks_optimistically() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let revision = store.put_companion(0, &new_companion("ene"), NOW).await?;
        assert_eq!(revision, 1);
        let clash = store.put_companion(0, &new_companion("ene"), NOW).await;
        assert!(matches!(
            clash,
            Err(StoreError::RevisionMismatch {
                expected: 0,
                actual: Some(1)
            })
        ));
        let stale = store.put_companion(5, &new_companion("ene"), NOW).await;
        assert!(matches!(
            stale,
            Err(StoreError::RevisionMismatch {
                expected: 5,
                actual: Some(1)
            })
        ));
        let stored = store
            .get_companion(&CompanionId::from("ene"))
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("companion missing")))?;
        assert_eq!(stored.profile.name, "ene");
        assert_eq!(stored.revision, 1);
        assert_eq!(stored.presence_epoch, 0);
        assert_eq!(store.list_companions().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn presence_handoff_counts_epochs() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store.put_companion(0, &new_companion("ene"), NOW).await?;
        let client = ClientId::from("desktop");
        let epoch = store
            .set_companion_presence(
                &CompanionId::from("ene"),
                Some(&client),
                false,
                "2026-01-01T00:00:01Z",
            )
            .await?;
        assert_eq!(epoch, 1);
        let epoch = store
            .set_companion_presence(
                &CompanionId::from("ene"),
                None,
                true,
                "2026-01-01T00:00:02Z",
            )
            .await?;
        assert_eq!(epoch, 2);
        let stored = store
            .get_companion(&CompanionId::from("ene"))
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("companion missing")))?;
        assert_eq!(stored.presence_client_id, None);
        assert!(stored.dismissed);
        let missing = store
            .set_companion_presence(
                &CompanionId::from("ghost"),
                None,
                false,
                "2026-01-01T00:00:03Z",
            )
            .await;
        assert!(matches!(missing, Err(StoreError::NotFound(_))));
        store
            .set_quiet_until(
                &CompanionId::from("ene"),
                Some("2026-01-02T00:00:00Z"),
                "2026-01-01T00:00:04Z",
            )
            .await?;
        let stored = store
            .get_companion(&CompanionId::from("ene"))
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("companion missing")))?;
        assert_eq!(stored.quiet_until.as_deref(), Some("2026-01-02T00:00:00Z"));
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_companion_takes_only_its_exclusive_messages() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for companion in ["ene", "mio"] {
            store
                .put_companion(0, &new_companion(companion), NOW)
                .await?;
        }
        let shared = say(&store, "shared text", &["ene", "mio"]).await?;
        let exclusive = say(&store, "ene only text", &["ene"]).await?;
        store
            .delete_companion(&CompanionId::from("ene"), false, NOW)
            .await?;
        assert!(
            store
                .get_companion(&CompanionId::from("ene"))
                .await?
                .is_none()
        );
        // The shared message survives in the master log and mio's timeline.
        let master = store.list_history(None, None, None, 10).await?;
        assert_eq!(master.messages.len(), 1);
        assert_eq!(master.messages[0].id, shared.id);
        let mio = store
            .list_history(Some(&CompanionId::from("mio")), None, None, 10)
            .await?;
        assert_eq!(mio.messages.len(), 1);
        assert_eq!(mio.messages[0].id, shared.id);
        // The exclusive message is gone from the master log too.
        assert!(master.messages.iter().all(|m| m.id != exclusive.id));
        Ok(())
    }

    #[tokio::test]
    async fn a_deleted_companion_leaves_no_work_behind() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for companion in ["ene", "mio"] {
            store
                .put_companion(0, &new_companion(companion), NOW)
                .await?;
            let owner = companion.to_owned();
            let statements = [
                "INSERT INTO work_sessions VALUES (?1, ?1, 'g', 'user', 'idle', 'h', NULL, 't', 't')",
                "INSERT INTO work_runs VALUES (?1, ?1, 'i', 'done', NULL, NULL, 't', NULL)",
                "INSERT INTO interactions VALUES (?1, ?1, NULL, NULL, 'p', '{}', '{}', 'pending', 't',
                    NULL)",
                "INSERT INTO inbox VALUES (?1, ?1, 'k', '{}', NULL, 0, NULL, 't')",
            ];
            store
                .write(move |connection| {
                    for statement in statements {
                        connection.execute(statement, params![owner])?;
                    }
                    Ok(())
                })
                .await?;
        }
        store
            .delete_companion(&CompanionId::from("ene"), false, NOW)
            .await?;
        for table in ["work_sessions", "work_runs", "interactions", "inbox"] {
            let left: Vec<String> = store
                .read(move |connection| {
                    let mut statement = connection.prepare(&format!("SELECT id FROM {table}"))?;
                    let ids = statement
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(ids)
                })
                .await?;
            assert_eq!(left, vec!["mio".to_owned()], "{table}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn deleting_shared_messages_leaves_other_timelines() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store.put_companion(0, &new_companion("ene"), NOW).await?;
        store.put_companion(0, &new_companion("mio"), NOW).await?;
        // A message authored by ene, witnessed by both companions.
        let authored = store
            .append_message(
                &NewMessage {
                    id: MessageId::new_uuid(),
                    speaker_kind: SpeakerKind::Companion,
                    companion_id: Some(CompanionId::from("ene")),
                    speaker_name: "ene".to_owned(),
                    turn_id: None,
                    origin_utterance_id: None,
                    origin_client_id: None,
                    input: None,
                    text: "ene said this".to_owned(),
                    attachments_json: "[]".to_owned(),
                    interrupted: false,
                    internal_tool_json: None,
                    created_at: NOW.to_owned(),
                },
                &[CompanionId::from("ene"), CompanionId::from("mio")],
            )
            .await?;
        // Mio holds a summary computed over a timeline that still contains
        // the authored message.
        store
            .save_summary(&SummaryUpdate {
                companion_id: CompanionId::from("mio"),
                up_to_message_id: authored.id.clone(),
                up_to_message_seq: authored.seq,
                summary_text: "mio summary".to_owned(),
                updated_at: NOW.to_owned(),
            })
            .await?;
        store
            .delete_companion(&CompanionId::from("ene"), true, NOW)
            .await?;
        // The authored message left the master log and mio's timeline.
        assert!(
            store
                .list_history(None, None, None, 10)
                .await?
                .messages
                .iter()
                .all(|m| m.id != authored.id)
        );
        assert_eq!(
            store
                .list_history(Some(&CompanionId::from("mio")), None, None, 10)
                .await?
                .messages
                .len(),
            0
        );
        // Mio's timeline moved, so its stale summary was deleted.
        assert!(
            store
                .get_summary(&CompanionId::from("mio"))
                .await?
                .is_none()
        );
        Ok(())
    }
}
