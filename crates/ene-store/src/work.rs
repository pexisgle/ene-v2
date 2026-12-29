//! Work sessions, their runs, the interactions waiting for an answer, and
//! the inbox a finished run drops its result into. The status vocabularies
//! below are only the words the store itself needs for restart recovery;
//! every other status is the kernel's business and passes through as text.

use crate::db::{CoreStore, Result, StoreError, other};
use ene_domain::id::{CompanionId, InteractionId, PluginId, WorkRunId, WorkSessionId};
use ene_domain::types::WorkOrigin;

/// The run status of a run the host is executing. After a restart every run
/// still in this status is marked [`RUN_STATUS_UNKNOWN`]: the host cannot
/// know how it ended.
pub const RUN_STATUS_RUNNING: &str = "running";
/// The run status of a run whose outcome the host lost.
pub const RUN_STATUS_UNKNOWN: &str = "unknown";
/// The interaction status of a confirmation still waiting for an answer.
pub const INTERACTION_STATUS_PENDING: &str = "pending";

/// One work session as stored: one goal, worked by one harness plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkSessionRecord {
    /// The session's own id.
    pub id: WorkSessionId,
    /// The companion the session works for.
    pub companion_id: CompanionId,
    /// What the session is for.
    pub goal: String,
    /// What started the session.
    pub origin: WorkOrigin,
    /// The kernel's status word.
    pub status: String,
    /// The harness plugin executing the session.
    pub harness_plugin_id: PluginId,
    /// The harness's own saved state, when it has one.
    pub harness_state_json: Option<String>,
    /// When the session was created.
    pub created_at: String,
    /// When the row was last written.
    pub updated_at: String,
}

/// One run inside a work session.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkRunRecord {
    /// The run's own id.
    pub id: WorkRunId,
    /// The session the run belongs to.
    pub session_id: WorkSessionId,
    /// What the run was asked to do.
    pub instruction: String,
    /// The kernel's status word.
    pub status: String,
    /// The run's result, when it finished.
    pub result_text: Option<String>,
    /// The checkpoint a waiting run can be resumed from, when saved.
    pub checkpoint_json: Option<String>,
    /// When the run started.
    pub started_at: String,
    /// When the run finished, when it did.
    pub finished_at: Option<String>,
}

/// One confirmation waiting for an answer.
#[derive(Clone, Debug, PartialEq)]
pub struct InteractionRecord {
    /// The interaction's own id.
    pub id: InteractionId,
    /// The companion the confirmation is for.
    pub companion_id: CompanionId,
    /// The session that raised it, when any.
    pub session_id: Option<WorkSessionId>,
    /// The run that raised it, when any.
    pub run_id: Option<WorkRunId>,
    /// The plugin that raised it.
    pub plugin_id: PluginId,
    /// The call frozen as it was when the hooks started.
    pub frozen_call_json: String,
    /// What the answerer is asked.
    pub request_json: String,
    /// The kernel's status word.
    pub status: String,
    /// When the interaction was created.
    pub created_at: String,
    /// When the interaction stops being answerable, when set.
    pub expires_at: Option<String>,
}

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

/// One inbox item to enqueue.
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

/// The outcome a finished run reports.
#[derive(Clone, Debug)]
pub struct RunOutcome {
    /// The kernel's status word for the finished run.
    pub status: String,
    /// The run's result, when it has one.
    pub result_text: Option<String>,
}

/// The stored shape of a work session row.
#[derive(sqlx::FromRow)]
struct SessionRow {
    id: String,
    companion_id: String,
    goal: String,
    origin: String,
    status: String,
    harness_plugin_id: String,
    harness_state_json: Option<String>,
    created_at: String,
    updated_at: String,
}

impl SessionRow {
    fn into_record(self) -> Result<WorkSessionRecord> {
        Ok(WorkSessionRecord {
            id: WorkSessionId::from(self.id),
            companion_id: CompanionId::from(self.companion_id),
            goal: self.goal,
            origin: work_origin_from_db(&self.origin)?,
            status: self.status,
            harness_plugin_id: PluginId::from(self.harness_plugin_id),
            harness_state_json: self.harness_state_json,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct RunRow {
    id: String,
    session_id: String,
    instruction: String,
    status: String,
    result_text: Option<String>,
    checkpoint_json: Option<String>,
    started_at: String,
    finished_at: Option<String>,
}

impl RunRow {
    fn into_record(self) -> WorkRunRecord {
        WorkRunRecord {
            id: WorkRunId::from(self.id),
            session_id: WorkSessionId::from(self.session_id),
            instruction: self.instruction,
            status: self.status,
            result_text: self.result_text,
            checkpoint_json: self.checkpoint_json,
            started_at: self.started_at,
            finished_at: self.finished_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct InteractionRow {
    id: String,
    companion_id: String,
    session_id: Option<String>,
    run_id: Option<String>,
    plugin_id: String,
    frozen_call_json: String,
    request_json: String,
    status: String,
    created_at: String,
    expires_at: Option<String>,
}

impl InteractionRow {
    fn into_record(self) -> InteractionRecord {
        InteractionRecord {
            id: InteractionId::from(self.id),
            companion_id: CompanionId::from(self.companion_id),
            session_id: self.session_id.map(WorkSessionId::from),
            run_id: self.run_id.map(WorkRunId::from),
            plugin_id: PluginId::from(self.plugin_id),
            frozen_call_json: self.frozen_call_json,
            request_json: self.request_json,
            status: self.status,
            created_at: self.created_at,
            expires_at: self.expires_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct InboxRow {
    id: String,
    companion_id: String,
    kind: String,
    payload_json: String,
    ttl_at: Option<String>,
    attempts: u64,
    next_attempt_at: Option<String>,
    created_at: String,
}

impl InboxRow {
    fn into_record(self) -> InboxRecord {
        InboxRecord {
            id: self.id,
            companion_id: CompanionId::from(self.companion_id),
            kind: self.kind,
            payload_json: self.payload_json,
            ttl_at: self.ttl_at,
            attempts: self.attempts,
            next_attempt_at: self.next_attempt_at,
            created_at: self.created_at,
        }
    }
}

fn work_origin_to_db(origin: WorkOrigin) -> &'static str {
    match origin {
        WorkOrigin::User => "user",
        WorkOrigin::Schedule => "schedule",
        WorkOrigin::Proactive => "proactive",
    }
}

fn work_origin_from_db(value: &str) -> Result<WorkOrigin> {
    match value {
        "user" => Ok(WorkOrigin::User),
        "schedule" => Ok(WorkOrigin::Schedule),
        "proactive" => Ok(WorkOrigin::Proactive),
        found => Err(other(anyhow::anyhow!("unknown work origin {found:?}"))),
    }
}

impl CoreStore {
    /// Inserts or replaces a work session row.
    pub async fn put_work_session(&self, session: &WorkSessionRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO work_sessions (id, companion_id, goal, origin, status,
                 harness_plugin_id, harness_state_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (id) DO UPDATE SET
               companion_id = excluded.companion_id, goal = excluded.goal,
               origin = excluded.origin, status = excluded.status,
               harness_plugin_id = excluded.harness_plugin_id,
               harness_state_json = excluded.harness_state_json,
               updated_at = excluded.updated_at",
        )
        .bind(session.id.as_str())
        .bind(session.companion_id.as_str())
        .bind(&session.goal)
        .bind(work_origin_to_db(session.origin))
        .bind(&session.status)
        .bind(session.harness_plugin_id.as_str())
        .bind(&session.harness_state_json)
        .bind(&session.created_at)
        .bind(&session.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The work session stored under `id`, when present.
    pub async fn get_work_session(&self, id: &WorkSessionId) -> Result<Option<WorkSessionRecord>> {
        let row = sqlx::query_as::<_, SessionRow>("SELECT * FROM work_sessions WHERE id = ?1")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        row.map(SessionRow::into_record).transpose()
    }

    /// Every work session of one companion (all when `None`), oldest first.
    pub async fn list_work_sessions(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Result<Vec<WorkSessionRecord>> {
        let rows = sqlx::query_as::<_, SessionRow>(
            "SELECT * FROM work_sessions WHERE (?1 IS NULL OR companion_id = ?1) ORDER BY created_at",
        )
        .bind(companion_id.map(CompanionId::as_str))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(SessionRow::into_record).collect()
    }

    /// Deletes a work session; its runs go through the foreign key cascade.
    pub async fn delete_work_session(&self, id: &WorkSessionId) -> Result<()> {
        sqlx::query("DELETE FROM work_sessions WHERE id = ?1")
            .bind(id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Inserts or replaces a work run row.
    pub async fn put_work_run(&self, run: &WorkRunRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO work_runs (id, session_id, instruction, status, result_text,
                 checkpoint_json, started_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (id) DO UPDATE SET
               instruction = excluded.instruction, status = excluded.status,
               result_text = excluded.result_text, checkpoint_json = excluded.checkpoint_json,
               finished_at = excluded.finished_at",
        )
        .bind(run.id.as_str())
        .bind(run.session_id.as_str())
        .bind(&run.instruction)
        .bind(&run.status)
        .bind(&run.result_text)
        .bind(&run.checkpoint_json)
        .bind(&run.started_at)
        .bind(&run.finished_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The work run stored under `id`, when present.
    pub async fn get_work_run(&self, id: &WorkRunId) -> Result<Option<WorkRunRecord>> {
        let row = sqlx::query_as::<_, RunRow>("SELECT * FROM work_runs WHERE id = ?1")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(RunRow::into_record))
    }

    /// Every run of one session, oldest first.
    pub async fn list_work_runs(&self, session_id: &WorkSessionId) -> Result<Vec<WorkRunRecord>> {
        let rows = sqlx::query_as::<_, RunRow>(
            "SELECT * FROM work_runs WHERE session_id = ?1 ORDER BY started_at",
        )
        .bind(session_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(RunRow::into_record).collect())
    }

    /// Deletes a work run; deleting one that is gone succeeds.
    pub async fn delete_work_run(&self, id: &WorkRunId) -> Result<()> {
        sqlx::query("DELETE FROM work_runs WHERE id = ?1")
            .bind(id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Finishes a run and enqueues its inbox item in one transaction, so a
    /// crash never leaves a finished run without its delivery, or a delivery
    /// without its run.
    pub async fn finish_work_run_and_enqueue_inbox(
        &self,
        run_id: &WorkRunId,
        outcome: &RunOutcome,
        item: &NewInboxItem,
        now: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let finished = sqlx::query(
            "UPDATE work_runs SET status = ?2, result_text = ?3, finished_at = ?4 WHERE id = ?1",
        )
        .bind(run_id.as_str())
        .bind(&outcome.status)
        .bind(&outcome.result_text)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if finished.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!(
                "work run {}",
                run_id.as_str()
            )));
        }
        enqueue_inbox(&mut tx, item, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Marks every run still [`RUN_STATUS_RUNNING`] as [`RUN_STATUS_UNKNOWN`],
    /// for host restart recovery. Runs waiting for a confirmation keep their
    /// status and checkpoint so they can be resumed. Returns how many runs
    /// were marked.
    pub async fn mark_interrupted_runs_unknown(&self, now: &str) -> Result<u64> {
        let marked =
            sqlx::query("UPDATE work_runs SET status = ?2, finished_at = ?3 WHERE status = ?1")
                .bind(RUN_STATUS_RUNNING)
                .bind(RUN_STATUS_UNKNOWN)
                .bind(now)
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(marked)
    }

    /// Inserts or replaces an interaction row.
    pub async fn put_interaction(&self, interaction: &InteractionRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO interactions (id, companion_id, session_id, run_id, plugin_id,
                 frozen_call_json, request_json, status, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (id) DO UPDATE SET
               status = excluded.status, expires_at = excluded.expires_at,
               request_json = excluded.request_json",
        )
        .bind(interaction.id.as_str())
        .bind(interaction.companion_id.as_str())
        .bind(interaction.session_id.as_ref().map(WorkSessionId::as_str))
        .bind(interaction.run_id.as_ref().map(WorkRunId::as_str))
        .bind(interaction.plugin_id.as_str())
        .bind(&interaction.frozen_call_json)
        .bind(&interaction.request_json)
        .bind(&interaction.status)
        .bind(&interaction.created_at)
        .bind(&interaction.expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The interaction stored under `id`, when present.
    pub async fn get_interaction(&self, id: &InteractionId) -> Result<Option<InteractionRecord>> {
        let row = sqlx::query_as::<_, InteractionRow>("SELECT * FROM interactions WHERE id = ?1")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(InteractionRow::into_record))
    }

    /// Every interaction still waiting for an answer, oldest first.
    pub async fn list_pending_interactions(&self) -> Result<Vec<InteractionRecord>> {
        let rows = sqlx::query_as::<_, InteractionRow>(
            "SELECT * FROM interactions WHERE status = ?1 ORDER BY created_at",
        )
        .bind(INTERACTION_STATUS_PENDING)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(InteractionRow::into_record).collect())
    }

    /// Deletes an interaction; deleting one that is gone succeeds.
    pub async fn delete_interaction(&self, id: &InteractionId) -> Result<()> {
        sqlx::query("DELETE FROM interactions WHERE id = ?1")
            .bind(id.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Enqueues one inbox item; an item with the same id is not duplicated.
    pub async fn enqueue_inbox_item(&self, item: &NewInboxItem, now: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        enqueue_inbox(&mut tx, item, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Every inbox item of one companion, oldest first.
    pub async fn list_inbox(&self, companion_id: &CompanionId) -> Result<Vec<InboxRecord>> {
        let rows = sqlx::query_as::<_, InboxRow>(
            "SELECT * FROM inbox WHERE companion_id = ?1 ORDER BY created_at",
        )
        .bind(companion_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(InboxRow::into_record).collect())
    }

    /// Counts one attempt and holds the item back until `next_attempt_at`, so a
    /// delivery that never started is tried again instead of being lost.
    pub async fn defer_inbox_item(&self, id: &str, next_attempt_at: &str) -> Result<()> {
        sqlx::query("UPDATE inbox SET attempts = attempts + 1, next_attempt_at = ?2 WHERE id = ?1")
            .bind(id)
            .bind(next_attempt_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes an inbox item; deleting one that is gone succeeds.
    pub async fn delete_inbox_item(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM inbox WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// The insert one enqueue shares with the atomic finish.
async fn enqueue_inbox(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    item: &NewInboxItem,
    now: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO inbox (id, companion_id, kind, payload_json, ttl_at, attempts, next_attempt_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, NULL, ?6)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(&item.id)
    .bind(item.companion_id.as_str())
    .bind(&item.kind)
    .bind(&item.payload_json)
    .bind(&item.ttl_at)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-01-01T00:00:00Z";

    fn session(id: &str, companion: &str) -> WorkSessionRecord {
        WorkSessionRecord {
            id: WorkSessionId::from(id),
            companion_id: CompanionId::from(companion),
            goal: "goal".to_owned(),
            origin: WorkOrigin::User,
            status: "active".to_owned(),
            harness_plugin_id: PluginId::from("ene.work"),
            harness_state_json: None,
            created_at: NOW.to_owned(),
            updated_at: NOW.to_owned(),
        }
    }

    fn run(id: &str, session_id: &str, status: &str) -> WorkRunRecord {
        WorkRunRecord {
            id: WorkRunId::from(id),
            session_id: WorkSessionId::from(session_id),
            instruction: "do it".to_owned(),
            status: status.to_owned(),
            result_text: None,
            checkpoint_json: None,
            started_at: NOW.to_owned(),
            finished_at: None,
        }
    }

    fn item(id: &str, companion: &str) -> NewInboxItem {
        NewInboxItem {
            id: id.to_owned(),
            companion_id: CompanionId::from(companion),
            kind: "run_finished".to_owned(),
            payload_json: "{}".to_owned(),
            ttl_at: None,
        }
    }

    #[tokio::test]
    async fn finishing_a_run_and_enqueuing_its_inbox_item_is_atomic() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store.put_work_session(&session("s1", "ene")).await?;
        store
            .put_work_run(&run("r1", "s1", RUN_STATUS_RUNNING))
            .await?;
        let outcome = RunOutcome {
            status: "succeeded".to_owned(),
            result_text: Some("done".to_owned()),
        };
        store
            .finish_work_run_and_enqueue_inbox(
                &WorkRunId::from("r1"),
                &outcome,
                &item("i1", "ene"),
                NOW,
            )
            .await?;
        let finished = store
            .get_work_run(&WorkRunId::from("r1"))
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("run missing")))?;
        assert_eq!(finished.status, "succeeded");
        assert_eq!(finished.result_text.as_deref(), Some("done"));
        assert_eq!(finished.finished_at.as_deref(), Some(NOW));
        assert_eq!(store.list_inbox(&CompanionId::from("ene")).await?.len(), 1);
        // A missing run fails and enqueues nothing.
        let missing = store
            .finish_work_run_and_enqueue_inbox(
                &WorkRunId::from("ghost"),
                &outcome,
                &item("i2", "ene"),
                NOW,
            )
            .await;
        assert!(matches!(missing, Err(StoreError::NotFound(_))));
        assert_eq!(store.list_inbox(&CompanionId::from("ene")).await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_deferred_item_counts_its_attempt_and_waits() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store.enqueue_inbox_item(&item("i1", "ene"), NOW).await?;
        let later = "2026-01-01T00:00:05Z";
        store.defer_inbox_item("i1", later).await?;
        let rows = store.list_inbox(&CompanionId::from("ene")).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].attempts, 1);
        assert_eq!(rows[0].next_attempt_at.as_deref(), Some(later));
        store.defer_inbox_item("i1", later).await?;
        store.defer_inbox_item("ghost", later).await?;
        let rows = store.list_inbox(&CompanionId::from("ene")).await?;
        assert_eq!(rows.len(), 1, "an unknown id changes nothing");
        assert_eq!(rows[0].attempts, 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_restart_marks_only_running_runs_unknown() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store.put_work_session(&session("s1", "ene")).await?;
        store
            .put_work_run(&run("r1", "s1", RUN_STATUS_RUNNING))
            .await?;
        store.put_work_run(&run("r2", "s1", "waiting")).await?;
        store.put_work_run(&run("r3", "s1", "succeeded")).await?;
        let marked = store.mark_interrupted_runs_unknown(NOW).await?;
        assert_eq!(marked, 1);
        let runs = store.list_work_runs(&WorkSessionId::from("s1")).await?;
        assert_eq!(runs[0].status, RUN_STATUS_UNKNOWN);
        assert_eq!(runs[0].finished_at.as_deref(), Some(NOW));
        assert_eq!(runs[1].status, "waiting");
        assert_eq!(runs[1].finished_at, None);
        assert_eq!(runs[2].status, "succeeded");
        // A second recovery marks nothing new.
        assert_eq!(store.mark_interrupted_runs_unknown(NOW).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn pending_interactions_are_listed_and_answered() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let mut interaction = InteractionRecord {
            id: InteractionId::new_uuid(),
            companion_id: CompanionId::from("ene"),
            session_id: Some(WorkSessionId::from("s1")),
            run_id: Some(WorkRunId::from("r1")),
            plugin_id: PluginId::from("ene.approval"),
            frozen_call_json: "{\"tool\":\"shell\"}".to_owned(),
            request_json: "{\"question\":\"may I?\"}".to_owned(),
            status: INTERACTION_STATUS_PENDING.to_owned(),
            created_at: NOW.to_owned(),
            expires_at: None,
        };
        store.put_interaction(&interaction).await?;
        assert_eq!(store.list_pending_interactions().await?.len(), 1);
        interaction.status = "answered".to_owned();
        store.put_interaction(&interaction).await?;
        assert_eq!(store.list_pending_interactions().await?.len(), 0);
        let stored = store
            .get_interaction(&interaction.id)
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("interaction missing")))?;
        assert_eq!(stored.status, "answered");
        assert_eq!(stored.frozen_call_json, "{\"tool\":\"shell\"}");
        Ok(())
    }

    #[tokio::test]
    async fn sessions_and_runs_roundtrip() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store.put_work_session(&session("s1", "ene")).await?;
        store.put_work_session(&session("s2", "mio")).await?;
        store
            .put_work_run(&run("r1", "s1", RUN_STATUS_RUNNING))
            .await?;
        let stored = store
            .get_work_session(&WorkSessionId::from("s1"))
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("session missing")))?;
        assert_eq!(stored.origin, WorkOrigin::User);
        assert_eq!(stored.harness_plugin_id.as_str(), "ene.work");
        assert_eq!(store.list_work_sessions(None).await?.len(), 2);
        assert_eq!(
            store
                .list_work_sessions(Some(&CompanionId::from("ene")))
                .await?
                .len(),
            1
        );
        assert_eq!(
            store
                .list_work_runs(&WorkSessionId::from("s1"))
                .await?
                .len(),
            1
        );
        // Deleting a session takes its runs through the cascade.
        store
            .delete_work_session(&WorkSessionId::from("s1"))
            .await?;
        assert_eq!(
            store
                .list_work_runs(&WorkSessionId::from("s1"))
                .await?
                .len(),
            0
        );
        Ok(())
    }
}
