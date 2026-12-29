//! The turns of one companion and the steps of each turn: what caused the
//! turn, its state, and the parts sent to the model and received back, kept
//! for reasoning replay.
//!
//! A turn and its steps are that companion's own record: they never enter
//! the history API, the search index, or another companion's timeline. The
//! state vocabulary is the kernel's; the store only needs to know that a turn
//! with no `ended_at` is still running, for restart recovery.

use crate::db::{CoreStore, Result, RowExt, StoreError, other};
use ene_domain::id::{ClientId, CompanionId, ConnectionId, TurnId, UtteranceId};
use rusqlite::{Connection, params};

/// The kind of one turn step: what was sent to the model, what the model
/// returned, or a tool result fed back in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnStepKind {
    /// Everything sent to the model for one inference round.
    Input,
    /// What the model returned, reasoning and tool calls included.
    Response,
    /// A tool result fed back into the next round.
    ToolResult,
}

impl TurnStepKind {
    fn to_db(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Response => "response",
            Self::ToolResult => "tool_result",
        }
    }

    fn from_db(value: &str) -> Result<Self> {
        match value {
            "input" => Ok(Self::Input),
            "response" => Ok(Self::Response),
            "tool_result" => Ok(Self::ToolResult),
            found => Err(other(anyhow::anyhow!("unknown turn step kind {found:?}"))),
        }
    }
}

/// One dialogue turn as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnRecord {
    /// The turn's own id.
    pub id: TurnId,
    /// The companion the turn belongs to.
    pub companion_id: CompanionId,
    /// The kind of stimulus that caused the turn.
    pub cause_kind: String,
    /// The heading shown above the companion's answer, when any.
    pub cause_label: Option<String>,
    /// The sentence shown to the model, when any.
    pub cause_text: Option<String>,
    /// The utterance the turn originated from, when any.
    pub utterance_id: Option<UtteranceId>,
    /// The client the utterance came from, when any.
    pub client_id: Option<ClientId>,
    /// The kernel's state word.
    pub state: String,
    /// Why the turn failed, when it did.
    pub failure_reason: Option<String>,
    /// When the turn started.
    pub started_at: String,
    /// When the turn ended, when it has.
    pub ended_at: Option<String>,
}

/// One turn to create. `failure_reason` and `ended_at` start out unset.
#[derive(Clone, Debug)]
pub struct NewTurn {
    /// The turn's own id, chosen by the caller.
    pub id: TurnId,
    /// The companion the turn belongs to.
    pub companion_id: CompanionId,
    /// The kind of stimulus that caused the turn.
    pub cause_kind: String,
    /// The heading shown above the companion's answer, when any.
    pub cause_label: Option<String>,
    /// The sentence shown to the model, when any.
    pub cause_text: Option<String>,
    /// The utterance the turn originated from, when any.
    pub utterance_id: Option<UtteranceId>,
    /// The client the utterance came from, when any.
    pub client_id: Option<ClientId>,
    /// The initial state word, usually `thinking`.
    pub state: String,
    /// When the turn started.
    pub started_at: String,
}

/// One step of a turn as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnStepRecord {
    /// The turn the step belongs to.
    pub turn_id: TurnId,
    /// The step's position within the turn; never repeats inside a turn.
    pub position: i64,
    /// What the step holds.
    pub kind: TurnStepKind,
    /// The parts of the step, as stored JSON.
    pub parts_json: String,
    /// The connection the model call went over, when any.
    pub connection_id: Option<ConnectionId>,
    /// The model that produced the step, when any.
    pub model: Option<String>,
}

/// One step to append to a turn.
#[derive(Clone, Debug)]
pub struct NewTurnStep {
    /// The turn the step belongs to.
    pub turn_id: TurnId,
    /// The step's position within the turn, chosen by the caller.
    pub position: i64,
    /// What the step holds.
    pub kind: TurnStepKind,
    /// The parts of the step, as stored JSON.
    pub parts_json: String,
    /// The connection the model call went over, when any.
    pub connection_id: Option<ConnectionId>,
    /// The model that produced the step, when any.
    pub model: Option<String>,
}

/// The stored shape of one turn row.
struct TurnRow {
    id: String,
    companion_id: String,
    cause_kind: String,
    cause_label: Option<String>,
    cause_text: Option<String>,
    utterance_id: Option<String>,
    client_id: Option<String>,
    state: String,
    failure_reason: Option<String>,
    started_at: String,
    ended_at: Option<String>,
}

impl TurnRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            companion_id: row.get("companion_id")?,
            cause_kind: row.get("cause_kind")?,
            cause_label: row.text("cause_label")?,
            cause_text: row.text("cause_text")?,
            utterance_id: row.text("utterance_id")?,
            client_id: row.text("client_id")?,
            state: row.get("state")?,
            failure_reason: row.text("failure_reason")?,
            started_at: row.get("started_at")?,
            ended_at: row.text("ended_at")?,
        })
    }

    fn into_record(self) -> TurnRecord {
        TurnRecord {
            id: TurnId::from(self.id),
            companion_id: CompanionId::from(self.companion_id),
            cause_kind: self.cause_kind,
            cause_label: self.cause_label,
            cause_text: self.cause_text,
            utterance_id: self.utterance_id.map(UtteranceId::from),
            client_id: self.client_id.map(ClientId::from),
            state: self.state,
            failure_reason: self.failure_reason,
            started_at: self.started_at,
            ended_at: self.ended_at,
        }
    }
}

/// The stored shape of one turn step row.
struct TurnStepRow {
    turn_id: String,
    position: i64,
    kind: String,
    parts_json: String,
    connection_id: Option<String>,
    model: Option<String>,
}

impl TurnStepRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            turn_id: row.get("turn_id")?,
            position: row.get("position")?,
            kind: row.get("kind")?,
            parts_json: row.get("parts_json")?,
            connection_id: row.text("connection_id")?,
            model: row.text("model")?,
        })
    }

    fn into_record(self) -> Result<TurnStepRecord> {
        Ok(TurnStepRecord {
            turn_id: TurnId::from(self.turn_id),
            position: self.position,
            kind: TurnStepKind::from_db(&self.kind)?,
            parts_json: self.parts_json,
            connection_id: self.connection_id.map(ConnectionId::from),
            model: self.model,
        })
    }
}

impl CoreStore {
    /// Creates a turn. The companion must exist; the foreign key enforces it.
    pub async fn create_turn(&self, turn: &NewTurn) -> Result<()> {
        let turn = turn.clone();
        self.write(move |connection| {
            connection.execute(
                "INSERT INTO turns (id, companion_id, cause_kind, cause_label, cause_text,
                     utterance_id, client_id, state, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    turn.id.as_str(),
                    turn.companion_id.as_str(),
                    turn.cause_kind,
                    turn.cause_label,
                    turn.cause_text,
                    turn.utterance_id.as_ref().map(UtteranceId::as_str),
                    turn.client_id.as_ref().map(ClientId::as_str),
                    turn.state,
                    turn.started_at,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Marks a turn finished with `state`, its `failure_reason` when it
    /// failed, and `ended_at`.
    pub async fn finish_turn(
        &self,
        turn_id: &TurnId,
        state: &str,
        failure_reason: Option<&str>,
        ended_at: &str,
    ) -> Result<()> {
        let id = turn_id.clone();
        let state = state.to_owned();
        let failure_reason = failure_reason.map(str::to_owned);
        let ended_at = ended_at.to_owned();
        self.write(move |connection| {
            let updated = connection.execute(
                "UPDATE turns SET state = ?2, failure_reason = ?3, ended_at = ?4 WHERE id = ?1",
                params![id.as_str(), state, failure_reason, ended_at],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound(format!("turn {}", id.as_str())));
            }
            Ok(())
        })
        .await
    }

    /// Appends one step to a turn. The turn must exist; the foreign key
    /// enforces it. Positions are chosen by the caller and must not repeat
    /// within the turn.
    pub async fn append_turn_step(&self, step: &NewTurnStep) -> Result<()> {
        let step = step.clone();
        self.write(move |connection| {
            connection.execute(
                "INSERT INTO turn_steps (turn_id, position, kind, parts_json, connection_id,
                     model)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    step.turn_id.as_str(),
                    step.position,
                    step.kind.to_db(),
                    step.parts_json,
                    step.connection_id.as_ref().map(ConnectionId::as_str),
                    step.model,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// A companion's turns, oldest first, each with its steps in position
    /// order. `since_started_at` limits the result to turns started after
    /// that moment, e.g. everything since the last compaction.
    pub async fn list_turns_with_steps(
        &self,
        companion_id: &CompanionId,
        since_started_at: Option<&str>,
    ) -> Result<Vec<(TurnRecord, Vec<TurnStepRecord>)>> {
        let companion = companion_id.clone();
        let since = since_started_at.map(str::to_owned);
        self.read(move |connection| load_turns(connection, &companion, since.as_deref()))
            .await
    }

    /// Marks every turn still running (no `ended_at`) as failed, for restart
    /// recovery: after a host restart no turn can still be in flight.
    /// Returns how many turns were marked.
    pub async fn mark_running_turns_failed(&self, ended_at: &str) -> Result<u64> {
        let ended_at = ended_at.to_owned();
        let marked = self
            .write(move |connection| {
                let marked = connection.execute(
                    "UPDATE turns SET state = 'failed',
                       failure_reason = COALESCE(failure_reason, 'host restarted'),
                       ended_at = ?1
                     WHERE ended_at IS NULL",
                    params![ended_at],
                )?;
                Ok(marked as u64)
            })
            .await?;
        Ok(marked)
    }
}

/// The turns of one companion, each with its steps.
fn load_turns(
    connection: &Connection,
    companion_id: &CompanionId,
    since: Option<&str>,
) -> Result<Vec<(TurnRecord, Vec<TurnStepRecord>)>> {
    let rows = match since {
        Some(since) => {
            let mut statement = connection.prepare(
                "SELECT id, companion_id, cause_kind, cause_label, cause_text, utterance_id,
                     client_id, state, failure_reason, started_at, ended_at
                 FROM turns WHERE companion_id = ?1 AND started_at > ?2
                 ORDER BY started_at, id",
            )?;
            statement
                .query_map(params![companion_id.as_str(), since], TurnRow::from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        None => {
            let mut statement = connection.prepare(
                "SELECT id, companion_id, cause_kind, cause_label, cause_text, utterance_id,
                     client_id, state, failure_reason, started_at, ended_at
                 FROM turns WHERE companion_id = ?1 ORDER BY started_at, id",
            )?;
            statement
                .query_map(params![companion_id.as_str()], TurnRow::from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    let mut turns = Vec::with_capacity(rows.len());
    for row in rows {
        let turn = row.into_record();
        let steps = load_steps(connection, &turn.id)?;
        turns.push((turn, steps));
    }
    Ok(turns)
}

/// The steps of one turn, in position order.
fn load_steps(connection: &Connection, turn_id: &TurnId) -> Result<Vec<TurnStepRecord>> {
    let steps = {
        let mut statement = connection.prepare(
            "SELECT turn_id, position, kind, parts_json, connection_id, model
             FROM turn_steps WHERE turn_id = ?1 ORDER BY position",
        )?;
        statement
            .query_map(params![turn_id.as_str()], TurnStepRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    steps.into_iter().map(TurnStepRow::into_record).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companions::NewCompanion;
    use ene_domain::types::Profile;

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

    async fn make_companion(store: &CoreStore, id: &str) -> Result<()> {
        store
            .put_companion(
                0,
                &NewCompanion {
                    id: CompanionId::from(id),
                    avatar_sha256: None,
                    profile: profile(id),
                    voices_json: "[]".to_owned(),
                },
                NOW,
            )
            .await?;
        Ok(())
    }

    fn new_turn(id: &str, companion: &str, started_at: &str) -> NewTurn {
        NewTurn {
            id: TurnId::from(id),
            companion_id: CompanionId::from(companion),
            cause_kind: "user_message".to_owned(),
            cause_label: Some("said".to_owned()),
            cause_text: Some("hello".to_owned()),
            utterance_id: Some(UtteranceId::from("u1")),
            client_id: Some(ClientId::from("desktop")),
            state: "thinking".to_owned(),
            started_at: started_at.to_owned(),
        }
    }

    fn step(turn_id: &str, position: i64, kind: TurnStepKind) -> NewTurnStep {
        NewTurnStep {
            turn_id: TurnId::from(turn_id),
            position,
            kind,
            parts_json: "[]".to_owned(),
            connection_id: Some(ConnectionId::from("conn")),
            model: Some("model".to_owned()),
        }
    }

    #[tokio::test]
    async fn a_turn_roundtrips_with_its_steps_in_order() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        store.create_turn(&new_turn("t1", "ene", NOW)).await?;
        store
            .append_turn_step(&step("t1", 0, TurnStepKind::Input))
            .await?;
        store
            .append_turn_step(&step("t1", 1, TurnStepKind::Response))
            .await?;
        store
            .append_turn_step(&step("t1", 2, TurnStepKind::ToolResult))
            .await?;
        store
            .finish_turn(
                &TurnId::from("t1"),
                "completed",
                None,
                "2026-01-01T00:00:01Z",
            )
            .await?;

        let turns = store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?;
        assert_eq!(turns.len(), 1);
        let (turn, steps) = &turns[0];
        assert_eq!(turn.id, TurnId::from("t1"));
        assert_eq!(turn.state, "completed");
        assert_eq!(turn.ended_at.as_deref(), Some("2026-01-01T00:00:01Z"));
        assert_eq!(turn.cause_label.as_deref(), Some("said"));
        assert_eq!(turn.utterance_id, Some(UtteranceId::from("u1")));
        assert_eq!(turn.client_id, Some(ClientId::from("desktop")));
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].kind, TurnStepKind::Input);
        assert_eq!(steps[1].kind, TurnStepKind::Response);
        assert_eq!(steps[2].kind, TurnStepKind::ToolResult);
        assert_eq!(steps[2].position, 2);
        assert_eq!(steps[0].connection_id, Some(ConnectionId::from("conn")));

        // Finishing a turn that does not exist is refused.
        assert!(matches!(
            store
                .finish_turn(&TurnId::from("ghost"), "completed", None, NOW)
                .await,
            Err(StoreError::NotFound(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn listing_filters_by_start_time_and_companion() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        store
            .create_turn(&new_turn("t1", "ene", "2026-01-01T00:00:00Z"))
            .await?;
        store
            .create_turn(&new_turn("t2", "ene", "2026-01-01T00:01:00Z"))
            .await?;
        store
            .create_turn(&new_turn("t3", "mio", "2026-01-01T00:02:00Z"))
            .await?;

        let all = store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?;
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0.id, TurnId::from("t1"));
        assert_eq!(all[1].0.id, TurnId::from("t2"));
        let since = store
            .list_turns_with_steps(&CompanionId::from("ene"), Some("2026-01-01T00:00:30Z"))
            .await?;
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].0.id, TurnId::from("t2"));
        // Another companion's turns never leak in.
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("mio"), None)
                .await?
                .len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn restart_marks_only_the_running_turns_failed() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        store.create_turn(&new_turn("t1", "ene", NOW)).await?;
        store.create_turn(&new_turn("t2", "ene", NOW)).await?;
        store
            .finish_turn(
                &TurnId::from("t1"),
                "completed",
                None,
                "2026-01-01T00:00:01Z",
            )
            .await?;

        let marked = store
            .mark_running_turns_failed("2026-01-01T00:10:00Z")
            .await?;
        assert_eq!(marked, 1);
        let turns = store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?;
        assert_eq!(turns[0].0.state, "completed");
        assert_eq!(turns[0].0.ended_at.as_deref(), Some("2026-01-01T00:00:01Z"));
        assert_eq!(turns[1].0.state, "failed");
        assert_eq!(turns[1].0.failure_reason.as_deref(), Some("host restarted"));
        assert_eq!(turns[1].0.ended_at.as_deref(), Some("2026-01-01T00:10:00Z"));
        // A second recovery pass finds nothing still running.
        assert_eq!(
            store
                .mark_running_turns_failed("2026-01-01T00:20:00Z")
                .await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_companion_takes_its_turns_and_steps() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        store.create_turn(&new_turn("t1", "ene", NOW)).await?;
        store
            .append_turn_step(&step("t1", 0, TurnStepKind::Input))
            .await?;
        store
            .delete_companion(&CompanionId::from("ene"), false, NOW)
            .await?;
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("ene"), None)
                .await?
                .len(),
            0
        );
        // The steps went with the turn through the foreign key cascade.
        let orphaned = store
            .read(|connection| {
                let count = connection.query_row("SELECT COUNT(*) FROM turn_steps", [], |row| {
                    row.get::<_, i64>(0)
                })?;
                Ok(count)
            })
            .await?;
        assert_eq!(orphaned, 0);
        Ok(())
    }
}
