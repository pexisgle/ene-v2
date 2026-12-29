//! The turns of one companion and the steps of each turn: what caused the
//! turn, its state, and the parts sent to the model and received back, kept
//! for reasoning replay.
//!
//! A turn and its steps are that companion's own record: they never enter
//! the history API, the search index, or another companion's timeline. Its
//! place in the history is the message sequence it comes after, so the order
//! of `messages` is the only order there is. The state vocabulary is the
//! kernel's; the store only needs to know that a turn with no `ended_at` is
//! still running, for restart recovery.

use crate::db::{CoreStore, Result, RowExt, StoreError, other};
use crate::timeline::{NewMessage, StoredMessage, append_stored_message, retract_trailing_message};
use ene_domain::id::{ClientId, CompanionId, ConnectionId, MessageId, TurnId, UtteranceId};
use rusqlite::{Connection, TransactionBehavior, params};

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
    pub step: Option<NewTurnStep>,
    /// The reply to save with the end, and the companions that witnessed it.
    pub reply: Option<(NewMessage, Vec<CompanionId>)>,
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
    message_id: Option<String>,
    after_seq: i64,
    local_only: bool,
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
            message_id: row.text("message_id")?,
            after_seq: row.get("after_seq")?,
            local_only: row.get("local_only")?,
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
            message_id: self.message_id.map(MessageId::from),
            after_seq: self.after_seq,
            local_only: self.local_only,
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
    /// Creates a turn with its input as step 0. The companion must exist; the
    /// foreign key enforces it.
    ///
    /// The turn's place in the history is a message sequence, so it is fixed
    /// in the same transaction that writes the turn: the answered message's
    /// own seq, or the newest sequence the companion has heard when something
    /// else woke it.
    pub async fn create_turn(&self, turn: &NewTurn) -> Result<()> {
        let turn = turn.clone();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let after_seq = match &turn.message {
                Some(message) => message.seq,
                None => newest_timeline_seq(&tx, &turn.companion_id)?,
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
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Ends one turn: its last step, its reply and its final state are written
    /// in one transaction, so nothing is half-written and nothing is lost. A
    /// turn that cannot be closed — or a reply that cannot be inserted — leaves
    /// the turn open with no step behind it.
    ///
    /// Answers the reply as stored, when the turn saved one.
    pub async fn end_turn(&self, ending: &TurnEnding) -> Result<Option<StoredMessage>> {
        let ending = ending.clone();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(step) = &ending.step {
                insert_step(&tx, step)?;
            }
            let reply = match &ending.reply {
                Some((message, witnesses)) => Some(append_stored_message(&tx, message, witnesses)?),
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
            tx.commit()?;
            Ok(reply)
        })
        .await
    }

    /// Appends one step to a turn. The turn must exist; the foreign key
    /// enforces it. Positions are chosen by the caller and must not repeat
    /// within the turn.
    pub async fn append_turn_step(&self, step: &NewTurnStep) -> Result<()> {
        let step = step.clone();
        self.write(move |connection| insert_step(connection, &step))
            .await
    }

    /// A companion's turns, ordered by the message sequence they come after,
    /// each with its steps in position order. `since` limits the result to
    /// turns at or after that sequence, e.g. everything since what the summary
    /// covers.
    pub async fn list_turns_with_steps(
        &self,
        companion_id: &CompanionId,
        since: Option<i64>,
    ) -> Result<Vec<(TurnRecord, Vec<TurnStepRecord>)>> {
        let companion = companion_id.clone();
        self.read(move |connection| load_turns(connection, &companion, since))
            .await
    }

    /// Closes the turns a restart left running, in one transaction: a turn
    /// that answered a message and recorded no answer at all takes that
    /// message back out of every timeline still trailing it, so the person can
    /// say it again. A message another companion already answered is no longer
    /// trailing and stays. Returns how many turns were marked.
    pub async fn recover_running_turns(&self, ended_at: &str) -> Result<u64> {
        let ended_at = ended_at.to_owned();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (companion_id, message_id) in unanswered_running_messages(&tx)? {
                retract_trailing_message(&tx, &companion_id, &message_id)?;
            }
            let marked = tx.execute(
                "UPDATE turns SET state = 'failed',
                   failure_reason = COALESCE(failure_reason, 'host restarted'),
                   ended_at = ?1
                 WHERE ended_at IS NULL",
                params![ended_at],
            )?;
            tx.commit()?;
            Ok(marked as u64)
        })
        .await
    }
}

/// Writes one turn step.
fn insert_step(connection: &Connection, step: &NewTurnStep) -> Result<()> {
    connection.execute(
        "INSERT INTO turn_steps (turn_id, position, kind, parts_json, connection_id, model)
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
}

/// The newest message sequence a companion has heard, or 0 when it has heard
/// nothing yet.
fn newest_timeline_seq(connection: &Connection, companion_id: &CompanionId) -> Result<i64> {
    let seq = connection.query_row(
        "SELECT COALESCE(MAX(message_seq), 0) FROM companion_timeline WHERE companion_id = ?1",
        params![companion_id.as_str()],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(seq)
}

/// The messages a running turn was answering and no turn at all has answered,
/// with each companion whose timeline still holds them: they belong back to the
/// person. A silent answer counts, though it left no message behind.
fn unanswered_running_messages(connection: &Connection) -> Result<Vec<(CompanionId, MessageId)>> {
    let rows = {
        let mut statement = connection.prepare(
            "SELECT ct.companion_id, ct.message_id FROM turns t
             JOIN companion_timeline ct ON ct.message_id = t.message_id
             WHERE t.ended_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM turns o JOIN turn_steps s ON s.turn_id = o.id
                   WHERE o.message_id = t.message_id
                     AND s.kind IN ('response', 'tool_result'))
             ORDER BY t.after_seq, t.rowid, ct.companion_id",
        )?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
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
    let mut statement = connection.prepare(
        "SELECT id, companion_id, cause_kind, cause_label, cause_text, utterance_id,
             client_id, message_id, after_seq, local_only, state, failure_reason,
             started_at, ended_at
         FROM turns WHERE companion_id = ?1 AND after_seq >= ?2
         ORDER BY after_seq, rowid",
    )?;
    let rows = statement
        .query_map(
            params![companion_id.as_str(), since.unwrap_or(i64::MIN)],
            TurnRow::from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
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
    use crate::timeline::{NewMessage, StoredMessage};
    use ene_domain::types::{Profile, SpeakerKind};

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

    /// One message of the person in the master log, witnessed by `witnesses`.
    async fn say(store: &CoreStore, text: &str, witnesses: &[&str]) -> Result<StoredMessage> {
        let witnesses: Vec<CompanionId> =
            witnesses.iter().map(|id| CompanionId::from(*id)).collect();
        let message = NewMessage {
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
        };
        store.append_message(&message, &witnesses).await
    }

    /// One message of `companion` itself, witnessed by `witnesses`.
    async fn answer(
        store: &CoreStore,
        companion: &str,
        text: &str,
        witnesses: &[&str],
    ) -> Result<StoredMessage> {
        let witnesses: Vec<CompanionId> =
            witnesses.iter().map(|id| CompanionId::from(*id)).collect();
        let message = NewMessage {
            id: MessageId::new_uuid(),
            speaker_kind: SpeakerKind::Companion,
            companion_id: Some(CompanionId::from(companion)),
            speaker_name: companion.to_owned(),
            turn_id: None,
            origin_utterance_id: None,
            origin_client_id: None,
            input: None,
            text: text.to_owned(),
            attachments_json: "[]".to_owned(),
            interrupted: false,
            internal_tool_json: None,
            created_at: NOW.to_owned(),
        };
        store.append_message(&message, &witnesses).await
    }

    /// A turn woken by something other than the person's words.
    fn new_turn(id: &str, companion: &str) -> NewTurn {
        NewTurn {
            id: TurnId::from(id),
            companion_id: CompanionId::from(companion),
            cause_kind: "time.idle".to_owned(),
            cause_label: Some("murmur".to_owned()),
            cause_text: Some("hello".to_owned()),
            utterance_id: Some(UtteranceId::from("u1")),
            client_id: Some(ClientId::from("desktop")),
            message: None,
            local_only: false,
            input_json: "[]".to_owned(),
            state: "thinking".to_owned(),
            started_at: NOW.to_owned(),
        }
    }

    /// A turn answering `message`.
    fn answering(id: &str, companion: &str, message: &StoredMessage) -> NewTurn {
        NewTurn {
            cause_kind: "user.text".to_owned(),
            message: Some(TurnMessage {
                id: message.id.clone(),
                seq: message.seq,
            }),
            ..new_turn(id, companion)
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

    /// One turn ending with `state` and nothing else.
    fn ending(turn_id: &str, state: &str) -> TurnEnding {
        TurnEnding {
            turn_id: TurnId::from(turn_id),
            state: state.to_owned(),
            failure_reason: None,
            ended_at: "2026-01-01T00:00:01Z".to_owned(),
            step: None,
            reply: None,
        }
    }

    /// One reply of `companion`, witnessed by `witnesses`.
    fn reply(companion: &str, text: &str, witnesses: &[&str]) -> (NewMessage, Vec<CompanionId>) {
        let message = NewMessage {
            id: MessageId::new_uuid(),
            speaker_kind: SpeakerKind::Companion,
            companion_id: Some(CompanionId::from(companion)),
            speaker_name: companion.to_owned(),
            turn_id: None,
            origin_utterance_id: None,
            origin_client_id: None,
            input: None,
            text: text.to_owned(),
            attachments_json: "[]".to_owned(),
            interrupted: false,
            internal_tool_json: None,
            created_at: NOW.to_owned(),
        };
        let witnesses = witnesses.iter().map(|id| CompanionId::from(*id)).collect();
        (message, witnesses)
    }

    #[tokio::test]
    async fn a_turn_roundtrips_with_its_steps_in_order() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        let said = say(&store, "hello", &["ene"]).await?;
        let mut turn = answering("t1", "ene", &said);
        turn.input_json = "{\"role\":\"user\"}".to_owned();
        turn.local_only = true;
        store.create_turn(&turn).await?;
        store
            .append_turn_step(&step("t1", 1, TurnStepKind::Response))
            .await?;
        store
            .append_turn_step(&step("t1", 2, TurnStepKind::ToolResult))
            .await?;
        store.end_turn(&ending("t1", "completed")).await?;

        let turns = store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?;
        assert_eq!(turns.len(), 1);
        let (turn, steps) = &turns[0];
        assert_eq!(turn.id, TurnId::from("t1"));
        assert_eq!(turn.cause_label.as_deref(), Some("murmur"));
        assert_eq!(turn.utterance_id, Some(UtteranceId::from("u1")));
        assert_eq!(turn.client_id, Some(ClientId::from("desktop")));
        assert_eq!(turn.after_seq, said.seq, "the turn comes after its message");
        assert_eq!(
            turn.message_id,
            Some(said.id.clone()),
            "the answered message is kept"
        );
        assert!(turn.local_only);
        assert_eq!(turn.state, "completed");
        assert_eq!(turn.ended_at.as_deref(), Some("2026-01-01T00:00:01Z"));
        // The input is written with the turn; only what the model returns is
        // written afterwards.
        let kinds: Vec<TurnStepKind> = steps.iter().map(|step| step.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TurnStepKind::Input,
                TurnStepKind::Response,
                TurnStepKind::ToolResult
            ]
        );
        assert_eq!(steps[0].position, 0);
        assert_eq!(steps[0].parts_json, "{\"role\":\"user\"}");
        assert_eq!(steps[0].connection_id, None);
        assert_eq!(steps[0].model, None);
        assert_eq!(steps[2].position, 2);

        // Ending a turn that does not exist is refused.
        assert!(matches!(
            store.end_turn(&ending("ghost", "completed")).await,
            Err(StoreError::NotFound(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_turn_whose_reply_cannot_be_saved_stays_open_with_no_step() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        let said = say(&store, "よく聞こえなかった", &["ene"]).await?;
        store.create_turn(&answering("t1", "ene", &said)).await?;
        // A message already holds the id the reply would use.
        let (taken, witnesses) = reply("ene", "先に言っておく", &["ene"]);
        store.append_message(&taken, &witnesses).await?;
        let duplicate = NewMessage {
            text: "あとで言うね".to_owned(),
            ..taken.clone()
        };
        let mut ending = ending("t1", "completed");
        ending.step = Some(step("t1", 1, TurnStepKind::Response));
        ending.reply = Some((duplicate, witnesses));
        assert!(
            store.end_turn(&ending).await.is_err(),
            "a reply that cannot be inserted fails the whole end"
        );

        let turns = store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?;
        let (record, steps) = &turns[0];
        assert_eq!(record.state, "thinking", "the turn was not closed");
        assert!(
            record.ended_at.is_none(),
            "the turn is still open, so it can end again"
        );
        assert_eq!(steps.len(), 1, "no step was written behind the reply");
        let texts = |page: crate::timeline::HistoryPage| -> Vec<String> {
            page.messages
                .into_iter()
                .map(|message| message.text)
                .collect()
        };
        assert_eq!(
            texts(
                store
                    .list_history(Some(&CompanionId::from("ene")), None, None, 10)
                    .await?
            ),
            ["よく聞こえなかった", "先に言っておく"],
            "nothing of the failed end reached the timeline"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_turn_that_answers_nothing_comes_after_what_was_heard() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        // A companion that heard nothing yet starts at the beginning.
        store.create_turn(&new_turn("t0", "ene")).await?;
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("ene"), None)
                .await?[0]
                .0
                .after_seq,
            0
        );
        let latest = say(&store, "だれかいる？", &["ene", "mio"]).await?;
        store.create_turn(&new_turn("t1", "ene")).await?;
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("ene"), None)
                .await?[1]
                .0
                .after_seq,
            latest.seq
        );
        // The other companion's timeline is its own.
        store.create_turn(&new_turn("t2", "mio")).await?;
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("mio"), None)
                .await?[0]
                .0
                .after_seq,
            latest.seq
        );
        Ok(())
    }

    #[tokio::test]
    async fn listing_orders_by_sequence_and_filters_since() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        let first = say(&store, "ひとつめ", &["ene"]).await?;
        let second = say(&store, "ふたつめ", &["ene"]).await?;
        // The order is the message sequence, not the order they were written.
        store.create_turn(&answering("t2", "ene", &second)).await?;
        store.create_turn(&answering("t1", "ene", &first)).await?;
        store.create_turn(&answering("t3", "mio", &second)).await?;

        let all = store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?;
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].0.id, TurnId::from("t1"));
        assert_eq!(all[1].0.id, TurnId::from("t2"));
        let since = store
            .list_turns_with_steps(&CompanionId::from("ene"), Some(second.seq))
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
    async fn recovery_takes_back_what_a_running_turn_never_answered() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for companion in ["ene", "mio", "shizuku"] {
            make_companion(&store, companion).await?;
        }
        // Nobody answered this one, so it goes back to the person.
        let unanswered = say(&store, "まだ返事のない話", &["ene"]).await?;
        store
            .create_turn(&answering("t1", "ene", &unanswered))
            .await?;
        // Another companion answered this one, so it is no longer trailing.
        let answered = say(&store, "ふたりで聞いた話", &["mio"]).await?;
        store
            .create_turn(&answering("t2", "mio", &answered))
            .await?;
        answer(&store, "ene", "わかるよ", &["mio"]).await?;
        // This turn already wrote an answer, so its message stays too.
        let started = say(&store, "話し始めた話", &["shizuku"]).await?;
        store
            .create_turn(&answering("t3", "shizuku", &started))
            .await?;
        store
            .append_turn_step(&step("t3", 1, TurnStepKind::Response))
            .await?;
        store.end_turn(&ending("t3", "completed")).await?;

        let marked = store.recover_running_turns("2026-01-01T00:10:00Z").await?;
        assert_eq!(marked, 2, "only the running turns were closed");
        let texts = |page: crate::timeline::HistoryPage| -> Vec<String> {
            page.messages
                .into_iter()
                .map(|message| message.text)
                .collect()
        };
        assert_eq!(
            texts(
                store
                    .list_history(Some(&CompanionId::from("ene")), None, None, 10)
                    .await?
            ),
            Vec::<String>::new(),
            "the unanswered message went back to the person"
        );
        assert_eq!(
            texts(
                store
                    .list_history(Some(&CompanionId::from("mio")), None, None, 10)
                    .await?
            ),
            ["ふたりで聞いた話", "わかるよ"]
        );
        assert_eq!(
            texts(
                store
                    .list_history(Some(&CompanionId::from("shizuku")), None, None, 10)
                    .await?
            ),
            ["話し始めた話"]
        );
        // The taken-back message left the master log with it.
        assert_eq!(
            store
                .list_history(None, None, None, 10)
                .await?
                .messages
                .len(),
            3
        );
        let turns = store
            .list_turns_with_steps(&CompanionId::from("ene"), None)
            .await?;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].0.failure_reason.as_deref(), Some("host restarted"));
        assert_eq!(turns[0].0.ended_at.as_deref(), Some("2026-01-01T00:10:00Z"));
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("shizuku"), None)
                .await?[0]
                .0
                .state,
            "completed"
        );
        // A second recovery pass finds nothing still running.
        assert_eq!(
            store.recover_running_turns("2026-01-01T00:20:00Z").await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn recovery_takes_an_unanswered_message_out_of_every_timeline() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        // Both companions were present, and neither answered it.
        let shared = say(&store, "ふたりとも聞いた話", &["ene", "mio"]).await?;
        store.create_turn(&answering("t1", "ene", &shared)).await?;
        store.create_turn(&answering("t2", "mio", &shared)).await?;

        assert_eq!(store.recover_running_turns(NOW).await?, 2);
        for companion in ["ene", "mio"] {
            assert_eq!(
                store
                    .list_history(Some(&CompanionId::from(companion)), None, None, 10)
                    .await?
                    .messages
                    .len(),
                0,
                "{companion} no longer holds it"
            );
        }
        // Nothing is left in the master log either.
        assert_eq!(
            store
                .list_history(None, None, None, 10)
                .await?
                .messages
                .len(),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn recovery_leaves_a_message_another_companion_answered_with_silence() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        let shared = say(&store, "ふたりとも聞いた話", &["ene", "mio"]).await?;
        // A silent answer is recorded but leaves no message behind, so what the
        // person said is still the last thing in the timeline.
        store.create_turn(&answering("t1", "ene", &shared)).await?;
        store
            .append_turn_step(&step("t1", 1, TurnStepKind::Response))
            .await?;
        store.end_turn(&ending("t1", "completed")).await?;
        store.create_turn(&answering("t2", "mio", &shared)).await?;

        assert_eq!(store.recover_running_turns(NOW).await?, 1);
        for companion in ["ene", "mio"] {
            assert_eq!(
                store
                    .list_history(Some(&CompanionId::from(companion)), None, None, 10)
                    .await?
                    .messages
                    .len(),
                1,
                "{companion} still holds it"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_companion_takes_its_turns_and_steps() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        store.create_turn(&new_turn("t1", "ene")).await?;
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
