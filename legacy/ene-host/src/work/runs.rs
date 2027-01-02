//! The tables delegated work lives in: a session per keeper, one row per
//! instruction, and the conversation an external agent keeps for a session.

use anyhow::Result;
use ene_core::text::truncate;
use ene_rpc::{self as w, WorkState};
use serde::Serialize;
use sqlx::{FromRow, Sqlite, SqliteConnection, Transaction};

/// What a run the last host did not finish is reported as.
pub(crate) const CUT_OFF_REPORT: &str = "ホストが再起動したため、完了を確認できません。";

/// What a person reads after stopping a session themselves.
pub(crate) const STOPPED_REPORT: &str = "作業を中断しました。実行済みの変更は元に戻りません。";

/// What a run reports when it failed for no reason the host knows.
pub(crate) const FAILED_REPORT: &str =
    "作業を完了できませんでした。外部操作の結果を確認してください。";

/// Where a run stands, as the database and the `work` tool write it. A run ends
/// once and never leaves an ended state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub(crate) enum State {
    Queued,
    Running,
    Completed,
    Stopped,
    Failed,
    Unknown,
}

/// One instruction waiting in a session.
#[derive(FromRow)]
pub(crate) struct Queued {
    pub(crate) id: String,
    pub(crate) instruction: String,
}

/// One instruction as the `work` tool lists it.
#[derive(FromRow)]
pub(crate) struct Run {
    pub(crate) id: String,
    pub(crate) state: State,
    pub(crate) instruction: String,
    pub(crate) report: String,
}

/// A session with the instruction it last reached.
#[derive(FromRow)]
pub(crate) struct Session {
    #[sqlx(rename = "session_id")]
    pub(crate) id: String,
    #[sqlx(flatten)]
    pub(crate) run: Run,
}

/// The companion a session belongs to.
pub(crate) async fn owner(db: &mut SqliteConnection, session: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT companion_id FROM work_sessions WHERE id=?")
            .bind(session)
            .fetch_optional(db)
            .await?,
    )
}

pub(crate) async fn add_session(
    db: &mut SqliteConnection,
    session: &str,
    companion: &str,
) -> Result<()> {
    sqlx::query("INSERT INTO work_sessions(id,companion_id) VALUES(?,?)")
        .bind(session)
        .bind(companion)
        .execute(db)
        .await?;
    Ok(())
}

/// How many instructions wait in the session.
pub(crate) async fn waiting_in(db: &mut SqliteConnection, session: &str) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM work_runs WHERE session_id=? AND state='queued'")
            .bind(session)
            .fetch_one(db)
            .await?,
    )
}

/// Adds one instruction to the session and answers its id.
pub(crate) async fn add_run(
    db: &mut SqliteConnection,
    session: &str,
    instruction: &str,
) -> Result<String> {
    let id = crate::actor::id();
    sqlx::query("INSERT INTO work_runs(id,session_id,instruction,state) VALUES(?,?,?,'queued')")
        .bind(&id)
        .bind(session)
        .bind(instruction)
        .execute(db)
        .await?;
    Ok(id)
}

/// The oldest instruction waiting in the session.
pub(crate) async fn next_queued(
    db: &mut SqliteConnection,
    session: &str,
) -> Result<Option<Queued>> {
    Ok(sqlx::query_as(
        "SELECT id,instruction FROM work_runs WHERE session_id=? AND state='queued'
         ORDER BY position LIMIT 1",
    )
    .bind(session)
    .fetch_optional(db)
    .await?)
}

/// Starts a queued run, so it is the one in flight in its session.
pub(crate) async fn start(db: &mut SqliteConnection, run: &str, started_at: i64) -> Result<()> {
    sqlx::query("UPDATE work_runs SET state='running',started_at=? WHERE id=? AND state='queued'")
        .bind(started_at)
        .bind(run)
        .execute(db)
        .await?;
    Ok(())
}

/// The last four instructions given to the session before `run`, as a run's
/// prompt reads them.
pub(crate) async fn history(db: &mut SqliteConnection, session: &str, run: &str) -> Result<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT instruction,report FROM work_runs
         WHERE session_id=? AND position < (SELECT position FROM work_runs WHERE id=?)
         ORDER BY position DESC LIMIT 4",
    )
    .bind(session)
    .bind(run)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .rev()
        .map(|(instruction, report)| {
            format!(
                "Instruction: {}\nReport: {}",
                truncate(&instruction, 1200),
                truncate(&report, 1200)
            )
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Ends a run with the state and the report it reached. A run that already
/// ended keeps what it said, so its end is written once.
pub(crate) async fn end(
    db: &mut SqliteConnection,
    run: &str,
    state: State,
    report: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE work_runs SET state=?,report=? WHERE id=? AND state IN ('queued','running')",
    )
    .bind(state)
    .bind(report)
    .bind(run)
    .execute(db)
    .await?;
    Ok(())
}

/// Settles every run the last host left in flight as unknown, answering each
/// with the companion to tell.
pub(crate) async fn cut_off(tx: &mut Transaction<'_, Sqlite>) -> Result<Vec<(String, String)>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT r.id,s.companion_id FROM work_runs r JOIN work_sessions s ON s.id=r.session_id
         WHERE r.state='running' ORDER BY r.position",
    )
    .fetch_all(&mut **tx)
    .await?;
    for (run, _) in &rows {
        end(&mut *tx, run, State::Unknown, CUT_OFF_REPORT).await?;
    }
    Ok(rows)
}

/// Stops every instruction still waiting in the session; the one in flight is
/// stopped when its own future returns.
pub(crate) async fn stop_waiting(
    db: &mut SqliteConnection,
    session: &str,
    report: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE work_runs SET state='stopped',report=? WHERE session_id=? AND state='queued'",
    )
    .bind(report)
    .bind(session)
    .execute(db)
    .await?;
    Ok(())
}

/// Whether the session has an instruction waiting or in flight.
pub(crate) async fn busy_session(db: &mut SqliteConnection, session: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM work_runs
         WHERE session_id=? AND state IN ('queued','running'))",
    )
    .bind(session)
    .fetch_one(db)
    .await?)
}

/// Whether the companion has an instruction waiting or in flight.
pub(crate) async fn busy(db: &mut SqliteConnection, companion: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM work_runs r JOIN work_sessions s ON s.id=r.session_id
         WHERE s.companion_id=? AND r.state IN ('queued','running'))",
    )
    .bind(companion)
    .fetch_one(db)
    .await?)
}

/// The sessions with an instruction waiting and none in flight.
pub(crate) async fn startable(db: &mut SqliteConnection) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT s.id FROM work_sessions s
         WHERE EXISTS(SELECT 1 FROM work_runs r WHERE r.session_id=s.id AND r.state='queued')
           AND NOT EXISTS(SELECT 1 FROM work_runs r WHERE r.session_id=s.id AND r.state='running')
         ORDER BY s.id",
    )
    .fetch_all(db)
    .await?)
}

/// The companion's most recent sessions, newest first, each with the run it
/// last reached.
pub(crate) async fn recent(
    db: &mut SqliteConnection,
    companion: &str,
    limit: i64,
) -> Result<Vec<Session>> {
    Ok(sqlx::query_as(
        "SELECT r.session_id,r.id,r.state,r.instruction,r.report
         FROM work_sessions s JOIN work_runs r ON r.id=
             (SELECT id FROM work_runs WHERE session_id=s.id ORDER BY position DESC LIMIT 1)
         WHERE s.companion_id=? ORDER BY r.position DESC LIMIT ?",
    )
    .bind(companion)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Every instruction the host keeps, oldest first, as the debug listing shows
/// them.
pub(crate) async fn all(db: &mut SqliteConnection) -> Result<Vec<w::WorkRun>> {
    #[derive(FromRow)]
    struct Row {
        #[sqlx(flatten)]
        run: Run,
        session_id: String,
        companion_id: String,
        started_at: i64,
    }

    let rows: Vec<Row> = sqlx::query_as(
        "SELECT r.id,r.session_id,s.companion_id,r.instruction,r.state,r.report,
                coalesce(r.started_at,0) AS started_at
         FROM work_runs r JOIN work_sessions s ON s.id=r.session_id ORDER BY r.position",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| w::WorkRun {
            id: row.run.id,
            session_id: row.session_id,
            companion_id: row.companion_id,
            instruction: row.run.instruction,
            state: match row.run.state {
                State::Queued => WorkState::Queued,
                State::Running => WorkState::Running,
                State::Completed => WorkState::Completed,
                State::Stopped => WorkState::Stopped,
                State::Failed => WorkState::Failed,
                State::Unknown => WorkState::Unknown,
            }
            .into(),
            report: row.run.report,
            started_at: row.started_at,
            ..Default::default()
        })
        .collect())
}

/// Forgets a companion's sessions, or every one. The runs and the agent
/// sessions go with the session they belong to.
pub(crate) async fn forget(db: &mut SqliteConnection, companion: Option<&str>) -> Result<()> {
    sqlx::query("DELETE FROM work_sessions WHERE ?1 IS NULL OR companion_id=?1")
        .bind(companion)
        .execute(db)
        .await?;
    Ok(())
}

/// The conversation the agent of `connection` kept for this session. Another
/// connection, or a revision of this one, starts the agent afresh.
pub(crate) async fn agent(
    db: &mut SqliteConnection,
    session: &str,
    connection: &w::Connection,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT agent_session FROM agent_sessions
         WHERE session_id=? AND connection_id=? AND connection_revision=?",
    )
    .bind(session)
    .bind(&connection.id)
    .bind(connection.revision)
    .fetch_optional(db)
    .await?)
}

/// Keeps the agent conversation of a session in place of the one before it.
pub(crate) async fn keep_agent(
    db: &mut SqliteConnection,
    session: &str,
    connection: &w::Connection,
    agent_session: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO agent_sessions(session_id,connection_id,connection_revision,agent_session)
         VALUES(?,?,?,?)
         ON CONFLICT(session_id) DO UPDATE SET connection_id=excluded.connection_id,
         connection_revision=excluded.connection_revision,agent_session=excluded.agent_session",
    )
    .bind(session)
    .bind(&connection.id)
    .bind(connection.revision)
    .bind(agent_session)
    .execute(db)
    .await?;
    Ok(())
}
