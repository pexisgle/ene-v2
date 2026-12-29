//! The companions table: who a companion is, where it is present, and what
//! deleting it takes with it.

use crate::db::{CoreStore, Result, StoreError, db_int, other, safe_sql};
use ene_domain::id::{ClientId, CompanionId};
use ene_domain::types::Profile;
use sqlx::SqlitePool;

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

#[derive(sqlx::FromRow)]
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

impl CoreStore {
    /// The companion stored under `id`, when present.
    pub async fn get_companion(&self, id: &CompanionId) -> Result<Option<StoredCompanion>> {
        let row = sqlx::query_as::<_, CompanionRow>("SELECT * FROM companions WHERE id = ?1")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        row.map(CompanionRow::into_stored).transpose()
    }

    /// Every companion, in id order.
    pub async fn list_companions(&self) -> Result<Vec<StoredCompanion>> {
        let rows = sqlx::query_as::<_, CompanionRow>("SELECT * FROM companions ORDER BY id")
            .fetch_all(&self.pool)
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
        if expected_revision == 0 {
            let inserted = sqlx::query(
                "INSERT INTO companions (id, revision, avatar_sha256, profile_json, voices_json, created_at, updated_at)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(new.id.as_str())
            .bind(&new.avatar_sha256)
            .bind(&profile_json)
            .bind(&new.voices_json)
            .bind(now)
            .execute(&self.pool)
            .await?;
            if inserted.rows_affected() == 1 {
                return Ok(1);
            }
            let actual = stored_revision(&self.pool, new.id.as_str()).await?;
            return Err(StoreError::RevisionMismatch {
                expected: 0,
                actual,
            });
        }
        let updated = sqlx::query(
            "UPDATE companions SET revision = revision + 1, avatar_sha256 = ?2, profile_json = ?3,
               voices_json = ?4, updated_at = ?5
             WHERE id = ?1 AND revision = ?6",
        )
        .bind(new.id.as_str())
        .bind(&new.avatar_sha256)
        .bind(&profile_json)
        .bind(&new.voices_json)
        .bind(now)
        .bind(db_int(expected_revision, "revision")?)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 1 {
            return Ok(expected_revision + 1);
        }
        let actual = stored_revision(&self.pool, new.id.as_str()).await?;
        Err(StoreError::RevisionMismatch {
            expected: expected_revision,
            actual,
        })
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
        let epoch = sqlx::query_scalar::<_, u64>(
            "UPDATE companions SET presence_client_id = ?2, dismissed = ?3,
               presence_epoch = presence_epoch + 1, updated_at = ?4
             WHERE id = ?1 RETURNING presence_epoch",
        )
        .bind(companion_id.as_str())
        .bind(client_id.map(ClientId::as_str))
        .bind(dismissed)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("companion {}", companion_id.as_str())))?;
        Ok(epoch)
    }

    /// Sets when the companion stops being proactive, or clears it with
    /// `None`.
    pub async fn set_quiet_until(
        &self,
        companion_id: &CompanionId,
        quiet_until: Option<&str>,
        now: &str,
    ) -> Result<()> {
        let updated =
            sqlx::query("UPDATE companions SET quiet_until = ?2, updated_at = ?3 WHERE id = ?1")
                .bind(companion_id.as_str())
                .bind(quiet_until)
                .bind(now)
                .execute(&self.pool)
                .await?;
        if updated.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!(
                "companion {}",
                companion_id.as_str()
            )));
        }
        Ok(())
    }

    /// Deletes a companion and the messages only it witnessed.
    ///
    /// The companion's timeline rows, summary and turns go with the row
    /// through the foreign key cascades, and its work, confirmations and inbox
    /// rows explicitly. A message no other companion's timeline references any
    /// more leaves the master log and the search index with it. When
    /// `delete_shared_messages` is set, the messages this companion authored
    /// additionally leave every other timeline and the master log; the
    /// companions whose timelines lose them have their stale summaries deleted,
    /// exactly as if their history had been erased.
    pub async fn delete_companion(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
        now: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let id = companion_id.as_str();
        if delete_shared_messages {
            remove_authored_messages(&mut tx, id, now).await?;
        }
        remove_exclusive_messages(&mut tx, id).await?;
        sqlx::query("DELETE FROM companions WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // These keep a companion id without a foreign key, so nothing else
        // removes them: a deleted companion must leave no work, confirmation or
        // inbox row behind.
        for table in ["work_sessions", "interactions", "inbox"] {
            sqlx::query(safe_sql(&format!(
                "DELETE FROM {table} WHERE companion_id = ?1"
            )))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.flush_erasure().await
    }
}

/// The revision a companion is stored at now, when it exists.
async fn stored_revision(pool: &SqlitePool, id: &str) -> Result<Option<u64>> {
    Ok(
        sqlx::query_scalar::<_, u64>("SELECT revision FROM companions WHERE id = ?1")
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Removes the messages `author_id` authored from every timeline and the
/// master log, and deletes the stale summary of every other companion whose
/// timeline loses one.
async fn remove_authored_messages(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    author_id: &str,
    now: &str,
) -> Result<()> {
    let affected: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT ct.companion_id FROM companion_timeline ct
         JOIN messages m ON m.id = ct.message_id
         WHERE m.companion_id = ?1 AND ct.companion_id <> ?1",
    )
    .bind(author_id)
    .fetch_all(&mut **tx)
    .await?;
    if !affected.is_empty() {
        // The touch statement already uses ?1 (updated_at), so its `IN` list
        // starts at ?2; the summaries statement numbers from ?1.
        let touch_list = crate::db::placeholders_from(2, affected.len());
        let summaries_list = crate::db::placeholders_from(1, affected.len());
        let mut touch = sqlx::query(safe_sql(&format!(
            "UPDATE companions SET updated_at = ?1 WHERE id IN ({touch_list})"
        )))
        .bind(now);
        let mut summaries = sqlx::query(safe_sql(&format!(
            "DELETE FROM companion_summaries WHERE companion_id IN ({summaries_list})"
        )));
        for companion in &affected {
            touch = touch.bind(companion);
            summaries = summaries.bind(companion);
        }
        touch.execute(&mut **tx).await?;
        summaries.execute(&mut **tx).await?;
    }
    sqlx::query("DELETE FROM messages_fts WHERE message_id IN (SELECT id FROM messages WHERE companion_id = ?1)")
        .bind(author_id)
        .execute(&mut **tx)
        .await?;
    // The timeline rows go through the foreign key cascade.
    sqlx::query("DELETE FROM messages WHERE companion_id = ?1")
        .bind(author_id)
        .execute(&mut **tx)
        .await?;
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
async fn remove_exclusive_messages(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    companion_id: &str,
) -> Result<()> {
    sqlx::query(safe_sql(&format!(
        "DELETE FROM messages_fts WHERE message_id IN ({EXCLUSIVE_MESSAGES})"
    )))
    .bind(companion_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(safe_sql(&format!(
        "DELETE FROM messages WHERE id IN ({EXCLUSIVE_MESSAGES})"
    )))
    .bind(companion_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::{NewMessage, SummaryUpdate};
    use ene_domain::id::MessageId;
    use ene_domain::types::SpeakerKind;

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

    #[tokio::test]
    async fn a_companion_roundtrips_and_locks_optimistically() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let revision = store
            .put_companion(0, &new_companion("ene"), "2026-01-01T00:00:00Z")
            .await?;
        assert_eq!(revision, 1);
        let clash = store
            .put_companion(0, &new_companion("ene"), "2026-01-01T00:00:00Z")
            .await;
        assert!(matches!(
            clash,
            Err(StoreError::RevisionMismatch {
                expected: 0,
                actual: Some(1)
            })
        ));
        let stale = store
            .put_companion(5, &new_companion("ene"), "2026-01-01T00:00:00Z")
            .await;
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
        store
            .put_companion(0, &new_companion("ene"), "2026-01-01T00:00:00Z")
            .await?;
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

    /// Appends one user message witnessed by the given companions.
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
                    client_message_id: None,
                    internal_tool_json: None,
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                },
                &witnesses,
            )
            .await
    }

    #[tokio::test]
    async fn deleting_a_companion_takes_only_its_exclusive_messages() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for companion in ["ene", "mio"] {
            store
                .put_companion(0, &new_companion(companion), "2026-01-01T00:00:00Z")
                .await?;
        }
        let shared = say(&store, "shared text", &["ene", "mio"]).await?;
        let exclusive = say(&store, "ene only text", &["ene"]).await?;
        store
            .delete_companion(&CompanionId::from("ene"), false, "2026-01-01T00:00:05Z")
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
                .put_companion(0, &new_companion(companion), "2026-01-01T00:00:00Z")
                .await?;
            for statement in [
                "INSERT INTO work_sessions VALUES (?1, ?1, 'g', 'user', 'idle', 'h', NULL, 't', 't')",
                "INSERT INTO work_runs VALUES (?1, ?1, 'i', 'done', NULL, NULL, 't', NULL)",
                "INSERT INTO interactions VALUES (?1, ?1, NULL, NULL, 'p', '{}', '{}', 'pending', 't', NULL)",
                "INSERT INTO inbox VALUES (?1, ?1, 'k', '{}', NULL, 0, NULL, 't')",
            ] {
                sqlx::query(statement)
                    .bind(companion)
                    .execute(&store.pool)
                    .await?;
            }
        }
        store
            .delete_companion(&CompanionId::from("ene"), false, "2026-01-01T00:00:05Z")
            .await?;
        for table in ["work_sessions", "work_runs", "interactions", "inbox"] {
            let left: Vec<String> =
                sqlx::query_scalar(safe_sql(&format!("SELECT id FROM {table}")))
                    .fetch_all(&store.pool)
                    .await?;
            assert_eq!(left, ["mio"], "{table}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn deleting_shared_messages_leaves_other_timelines() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store
            .put_companion(0, &new_companion("ene"), "2026-01-01T00:00:00Z")
            .await?;
        store
            .put_companion(0, &new_companion("mio"), "2026-01-01T00:00:00Z")
            .await?;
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
                    client_message_id: None,
                    internal_tool_json: None,
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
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
                updated_at: "2026-01-01T00:00:04Z".to_owned(),
            })
            .await?;
        store
            .delete_companion(&CompanionId::from("ene"), true, "2026-01-01T00:00:05Z")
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
