//! The turns of one companion and the steps of each turn: what caused the turn,
//! its state, and the parts sent to the model and received back, kept for
//! reasoning replay.
//!
//! A turn and its steps are that companion's own record: they never enter the
//! history API, the search index, or another companion's timeline. Its place in
//! the history is the message sequence it comes after, so the order of
//! `messages` is the only order there is. A turn with no `ended_at` is still
//! running, for restart recovery.

use super::timeline::{NewMessage, StoredMessage, append_stored_message, retract_trailing_message};
use crate::db::{CoreStore, EnumWords, Result, RowExt, StoreError, enum_column, enum_word};
use ene_domain::id::{ClientId, CompanionId, ConnectionId, MessageId, TurnId, UtteranceId};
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

/// How a step kind is stored, which is also how it is read back.
const STEP_KINDS: EnumWords<TurnStepKind> = &[
    ("input", TurnStepKind::Input),
    ("response", TurnStepKind::Response),
    ("tool_result", TurnStepKind::ToolResult),
];

/// The person's message one turn answers.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnMessage {
    /// The message the turn answers.
    pub id: MessageId,
    /// The message's own position in the log, which is also the sequence the
    /// turn comes after.
    pub seq: i64,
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
    /// The person's message the turn answers, when it answers one.
    pub message_id: Option<MessageId>,
    /// The message sequence the turn comes after.
    pub after_seq: i64,
    /// Whether the turn must not leave this machine.
    pub local_only: bool,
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
    /// The person's message the turn answers, when it answers one. Otherwise
    /// something else woke the companion and the turn comes after whatever the
    /// companion had heard by then.
    pub message: Option<TurnMessage>,
    /// Whether the turn must not leave this machine.
    pub local_only: bool,
    /// The input message the model was handed, as stored JSON.
    pub input_json: String,
    /// The initial state word, usually `thinking`.
    pub state: String,
    /// When the turn started.
    pub started_at: String,
}

/// One step of a turn, as it is appended and as it is read back.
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

/// The end of one turn, with everything it leaves behind written in the same
/// transaction: the last step it recorded, and the reply it showed.
#[derive(Clone, Debug)]
pub struct TurnEnding {
    /// The turn being closed.
    pub turn_id: TurnId,
    /// The kernel's state word.
    pub state: String,
    /// Why the turn failed, when it did.
    pub failure_reason: Option<String>,
    /// When the turn ended.
    pub ended_at: String,
    /// The last step to append as the turn ends, when any.
    pub step: Option<TurnStepRecord>,
    /// The reply to save with the end, and the companions that witnessed it.
    pub reply: Option<(NewMessage, Vec<CompanionId>)>,
}

/// Every column of one turn row, so the reading and the listing agree.
const TURN_COLUMNS: &str = "id, companion_id, cause_kind, cause_label, cause_text, utterance_id,
    client_id, message_id, after_seq, local_only, state, failure_reason, started_at, ended_at";

/// One turn row.
fn turn_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TurnRecord> {
    Ok(TurnRecord {
        id: TurnId::from(row.get::<_, String>("id")?),
        companion_id: CompanionId::from(row.get::<_, String>("companion_id")?),
        cause_kind: row.get("cause_kind")?,
        cause_label: row.text("cause_label")?,
        cause_text: row.text("cause_text")?,
        utterance_id: row.text("utterance_id")?.map(UtteranceId::from),
        client_id: row.text("client_id")?.map(ClientId::from),
        message_id: row.text("message_id")?.map(MessageId::from),
        after_seq: row.get("after_seq")?,
        local_only: row.get("local_only")?,
        state: row.get("state")?,
        failure_reason: row.text("failure_reason")?,
        started_at: row.get("started_at")?,
        ended_at: row.text("ended_at")?,
    })
}

/// One turn step row.
fn step_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TurnStepRecord> {
    Ok(TurnStepRecord {
        turn_id: TurnId::from(row.get::<_, String>("turn_id")?),
        position: row.get("position")?,
        kind: enum_column(row, "turn step kind", "kind", STEP_KINDS)?,
        parts_json: row.get("parts_json")?,
        connection_id: row.text("connection_id")?.map(ConnectionId::from),
        model: row.text("model")?,
    })
}

impl CoreStore {
    /// Creates a turn with its input as step 0. The companion must exist; the
    /// foreign key enforces it.
    ///
    /// The turn's place in the history is a message sequence, so it is fixed in
    /// the same transaction that writes the turn: the answered message's own
    /// seq, or the newest sequence the companion has heard when something else
    /// woke it.
    pub async fn create_turn(&self, turn: &NewTurn) -> Result<()> {
        let turn = turn.clone();
        self.write_tx(move |tx| {
            let after_seq = match &turn.message {
                Some(message) => message.seq,
                None => tx.query_row(
                    "SELECT COALESCE(MAX(message_seq), 0) FROM companion_timeline
                     WHERE companion_id = ?1",
                    params![turn.companion_id.as_str()],
                    |row| row.get::<_, i64>(0),
                )?,
            };
            tx.execute(
                "INSERT INTO turns (id, companion_id, cause_kind, cause_label, cause_text,
                     utterance_id, client_id, message_id, after_seq, local_only, state, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    turn.id.as_str(),
                    turn.companion_id.as_str(),
                    turn.cause_kind,
                    turn.cause_label,
                    turn.cause_text,
                    turn.utterance_id.as_ref().map(UtteranceId::as_str),
                    turn.client_id.as_ref().map(ClientId::as_str),
                    turn.message.as_ref().map(|message| message.id.as_str()),
                    after_seq,
                    turn.local_only,
                    turn.state,
                    turn.started_at,
                ],
            )?;
            tx.execute(
                "INSERT INTO turn_steps (turn_id, position, kind, parts_json)
                 VALUES (?1, 0, 'input', ?2)",
                params![turn.id.as_str(), turn.input_json],
            )?;
            Ok(())
        })
        .await
    }

    /// Ends one turn: its last step, its reply and its final state are written in
    /// one transaction, so nothing is half-written and nothing is lost. A turn
    /// that cannot be closed — or a reply that cannot be inserted — leaves the
    /// turn open with no step behind it. Answers the reply as stored, when the
    /// turn saved one.
    pub async fn end_turn(&self, ending: &TurnEnding) -> Result<Option<StoredMessage>> {
        let ending = ending.clone();
        self.write_tx(move |tx| {
            if let Some(step) = &ending.step {
                insert_step(tx, step)?;
            }
            let reply = match &ending.reply {
                Some((message, witnesses)) => Some(append_stored_message(tx, message, witnesses)?),
                None => None,
            };
            let updated = tx.execute(
                "UPDATE turns SET state = ?2, failure_reason = ?3, ended_at = ?4 WHERE id = ?1",
                params![
                    ending.turn_id.as_str(),
                    ending.state,
                    ending.failure_reason,
                    ending.ended_at,
                ],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound(format!(
                    "turn {}",
                    ending.turn_id.as_str()
                )));
            }
            Ok(reply)
        })
        .await
    }

    /// Appends one step to a turn. The turn must exist; the foreign key enforces
    /// it. Positions are chosen by the caller and must not repeat within the
    /// turn.
    pub async fn append_turn_step(&self, step: &TurnStepRecord) -> Result<()> {
        let step = step.clone();
        self.write(move |connection| insert_step(connection, &step))
            .await
    }

    /// A companion's turns, ordered by the message sequence they come after, each
    /// with its steps in position order. `since` limits the result to turns at or
    /// after that sequence, e.g. everything since what the summary covers.
    pub async fn list_turns_with_steps(
        &self,
        companion_id: &CompanionId,
        since: Option<i64>,
    ) -> Result<Vec<(TurnRecord, Vec<TurnStepRecord>)>> {
        let companion = companion_id.clone();
        self.read(move |connection| load_turns(connection, &companion, since))
            .await
    }

    /// Closes the turns a restart left running, in one transaction: a turn that
    /// answered a message and recorded no answer at all takes that message back
    /// out of every timeline still trailing it, so the person can say it again. A
    /// message another companion already answered is no longer trailing and
    /// stays. Returns how many turns were marked.
    pub async fn recover_running_turns(&self, ended_at: &str) -> Result<u64> {
        let ended_at = ended_at.to_owned();
        self.write_tx(move |tx| {
            for (companion_id, message_id) in unanswered_running_messages(tx)? {
                retract_trailing_message(tx, &companion_id, &message_id)?;
            }
            let marked = tx.execute(
                "UPDATE turns SET state = 'failed',
                   failure_reason = COALESCE(failure_reason, 'host restarted'),
                   ended_at = ?1
                 WHERE ended_at IS NULL",
                params![ended_at],
            )?;
            Ok(marked as u64)
        })
        .await
    }
}

/// Writes one turn step.
fn insert_step(connection: &Connection, step: &TurnStepRecord) -> Result<()> {
    connection.execute(
        "INSERT INTO turn_steps (turn_id, position, kind, parts_json, connection_id, model)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            step.turn_id.as_str(),
            step.position,
            enum_word("turn step kind", STEP_KINDS, &step.kind)?,
            step.parts_json,
            step.connection_id.as_ref().map(ConnectionId::as_str),
            step.model,
        ],
    )?;
    Ok(())
}

/// The messages a running turn was answering and no turn at all has answered,
/// with each companion whose timeline still holds them: they belong back to the
/// person. A silent answer counts, though it left no message behind.
fn unanswered_running_messages(connection: &Connection) -> Result<Vec<(CompanionId, MessageId)>> {
    let mut statement = connection.prepare(
        "SELECT ct.companion_id, ct.message_id FROM turns t
         JOIN companion_timeline ct ON ct.message_id = t.message_id
         WHERE t.ended_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM turns o JOIN turn_steps s ON s.turn_id = o.id
               WHERE o.message_id = t.message_id
                 AND s.kind IN ('response', 'tool_result'))
         ORDER BY t.after_seq, t.rowid, ct.companion_id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|(companion_id, message_id)| {
            (CompanionId::from(companion_id), MessageId::from(message_id))
        })
        .collect())
}

/// The turns of one companion, each with its steps.
fn load_turns(
    connection: &Connection,
    companion_id: &CompanionId,
    since: Option<i64>,
) -> Result<Vec<(TurnRecord, Vec<TurnStepRecord>)>> {
    let mut statement = connection.prepare(&format!(
        "SELECT {TURN_COLUMNS} FROM turns WHERE companion_id = ?1 AND after_seq >= ?2
         ORDER BY after_seq, rowid"
    ))?;
    let rows = statement
        .query_map(
            params![companion_id.as_str(), since.unwrap_or(i64::MIN)],
            turn_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut turns = Vec::with_capacity(rows.len());
    for turn in rows {
        let steps = load_steps(connection, &turn.id)?;
        turns.push((turn, steps));
    }
    Ok(turns)
}

/// The steps of one turn, in position order.
fn load_steps(connection: &Connection, turn_id: &TurnId) -> Result<Vec<TurnStepRecord>> {
    let mut statement = connection.prepare(
        "SELECT turn_id, position, kind, parts_json, connection_id, model
         FROM turn_steps WHERE turn_id = ?1 ORDER BY position",
    )?;
    let steps = statement
        .query_map(params![turn_id.as_str()], step_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(steps)
}
