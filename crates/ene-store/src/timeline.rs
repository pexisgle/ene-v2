//! The master message log, each companion's continuous timeline over it, the
//! sliding summaries, full-text search, trailing-message retraction, and
//! conversation erasure.
//!
//! A message leaves a companion's timeline only by retraction (a failed
//! turn's trailing message) or by erasure; there is no forgetting flag on
//! the message itself.

use crate::db::{CoreStore, Result, RowExt, StoreError, optional_query, other, placeholders_from};
use crate::japanese::{tokenize_columns, tokenize_for_query};
use crate::plugin_index;
use crate::plugin_kv::DATA_CLASS_CONVERSATION;
use ene_domain::id::{ClientId, CompanionId, MessageId, TurnId, UtteranceId};
use ene_domain::types::SpeakerKind;
use rusqlite::{Connection, TransactionBehavior, params, params_from_iter};
use std::collections::HashMap;

/// One message to append to the master log.
#[derive(Clone, Debug)]
pub struct NewMessage {
    /// The message's own id, chosen by the caller.
    pub id: MessageId,
    /// Who spoke.
    pub speaker_kind: SpeakerKind,
    /// The companion that authored the message, when the speaker is one.
    pub companion_id: Option<CompanionId>,
    /// The speaker's name, kept next to the text.
    pub speaker_name: String,
    /// The turn the message belongs to, when any.
    pub turn_id: Option<TurnId>,
    /// The utterance the turn originated from, when any.
    pub origin_utterance_id: Option<UtteranceId>,
    /// The client the utterance came from, when any.
    pub origin_client_id: Option<ClientId>,
    /// How the user's utterance arrived (`typed` or `voice`), when the
    /// speaker is the user.
    pub input: Option<String>,
    /// The visible text. Internal tool payloads stay in `internal_tool_json`,
    /// separate from the text a person reads.
    pub text: String,
    /// The message's attachments, as stored JSON.
    pub attachments_json: String,
    /// Whether the message was cut off mid-stream.
    pub interrupted: bool,
    /// The internal tool call behind the message, when it is one.
    pub internal_tool_json: Option<String>,
    /// When the message was said.
    pub created_at: String,
}

/// One message as stored, with the companions whose timelines witness it.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredMessage {
    /// The position in the master log; never repeats.
    pub seq: i64,
    /// The message's own id.
    pub id: MessageId,
    /// Who spoke.
    pub speaker_kind: SpeakerKind,
    /// The companion that authored the message, when the speaker is one.
    pub companion_id: Option<CompanionId>,
    /// The speaker's name.
    pub speaker_name: String,
    /// The turn the message belongs to, when any.
    pub turn_id: Option<TurnId>,
    /// The utterance the turn originated from, when any.
    pub origin_utterance_id: Option<UtteranceId>,
    /// The client the utterance came from, when any.
    pub origin_client_id: Option<ClientId>,
    /// How the user's utterance arrived (`typed` or `voice`), when the
    /// speaker is the user.
    pub input: Option<String>,
    /// The visible text.
    pub text: String,
    /// The message's attachments, as stored JSON.
    pub attachments_json: String,
    /// Whether the message was cut off mid-stream.
    pub interrupted: bool,
    /// The internal tool call behind the message, when it is one.
    pub internal_tool_json: Option<String>,
    /// When the message was said.
    pub created_at: String,
    /// The stimulus kind of the turn that produced this message, when any.
    pub cause_kind: Option<String>,
    /// The display heading of the turn that produced this message, when any.
    pub cause_label: Option<String>,
    /// The companions whose timelines currently witness the message.
    pub witness_companion_ids: Vec<CompanionId>,
}

/// One page of history, oldest first.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryPage {
    /// The messages of the page.
    pub messages: Vec<StoredMessage>,
    /// Whether more messages exist beyond this page in the direction it was
    /// read.
    pub has_more: bool,
    /// The newest message id in the whole filtered log, so a client can tell
    /// whether anything new arrived beyond this page.
    pub latest_message_id: Option<MessageId>,
}

/// The summary one companion's history is folded into.
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryRecord {
    /// Which companion the summary belongs to.
    pub companion_id: CompanionId,
    /// The newest message the summary covers.
    pub up_to_message_id: MessageId,
    /// The position of that message.
    pub up_to_message_seq: i64,
    /// The summary text.
    pub summary_text: String,
    /// When the summary was saved.
    pub updated_at: String,
}

/// A summary to save, computed by the caller over the companion's history.
#[derive(Clone, Debug)]
pub struct SummaryUpdate {
    /// Which companion the summary belongs to.
    pub companion_id: CompanionId,
    /// The newest message the summary covers.
    pub up_to_message_id: MessageId,
    /// The position of that message.
    pub up_to_message_seq: i64,
    /// The summary text.
    pub summary_text: String,
    /// When the summary is saved.
    pub updated_at: String,
}

/// One hit of a history search.
#[derive(Clone, Debug, PartialEq)]
pub struct HistorySearchHit {
    /// The position in the master log.
    pub seq: i64,
    /// The message's own id.
    pub id: MessageId,
    /// The speaker's name.
    pub speaker_name: String,
    /// The visible text.
    pub text: String,
    /// When the message was said.
    pub created_at: String,
}

/// The stored shape of one message row.
struct MessageRow {
    seq: i64,
    id: String,
    speaker_kind: String,
    companion_id: Option<String>,
    speaker_name: String,
    turn_id: Option<String>,
    origin_utterance_id: Option<String>,
    origin_client_id: Option<String>,
    input: Option<String>,
    text: String,
    attachments_json: String,
    interrupted: bool,
    internal_tool_json: Option<String>,
    created_at: String,
    cause_kind: Option<String>,
    cause_label: Option<String>,
}

impl MessageRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get("seq")?,
            id: row.get("id")?,
            speaker_kind: row.get("speaker_kind")?,
            companion_id: row.text("companion_id")?,
            speaker_name: row.get("speaker_name")?,
            turn_id: row.text("turn_id")?,
            origin_utterance_id: row.text("origin_utterance_id")?,
            origin_client_id: row.text("origin_client_id")?,
            input: row.text("input")?,
            text: row.get("text")?,
            attachments_json: row.get("attachments_json")?,
            interrupted: row.get("interrupted")?,
            internal_tool_json: row.text("internal_tool_json")?,
            created_at: row.get("created_at")?,
            cause_kind: row.text("cause_kind")?,
            cause_label: row.text("cause_label")?,
        })
    }

    fn into_stored(self, witnesses: Vec<CompanionId>) -> Result<StoredMessage> {
        Ok(StoredMessage {
            seq: self.seq,
            id: MessageId::from(self.id),
            speaker_kind: speaker_kind_from_db(&self.speaker_kind)?,
            companion_id: self.companion_id.map(CompanionId::from),
            speaker_name: self.speaker_name,
            turn_id: self.turn_id.map(TurnId::from),
            origin_utterance_id: self.origin_utterance_id.map(UtteranceId::from),
            origin_client_id: self.origin_client_id.map(ClientId::from),
            input: self.input,
            text: self.text,
            attachments_json: self.attachments_json,
            interrupted: self.interrupted,
            internal_tool_json: self.internal_tool_json,
            created_at: self.created_at,
            cause_kind: self.cause_kind,
            cause_label: self.cause_label,
            witness_companion_ids: witnesses,
        })
    }
}

/// The stored shape of one search hit.
struct SearchRow {
    seq: i64,
    id: String,
    speaker_name: String,
    text: String,
    created_at: String,
}

impl SearchRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            seq: row.get("seq")?,
            id: row.get("id")?,
            speaker_name: row.get("speaker_name")?,
            text: row.get("text")?,
            created_at: row.get("created_at")?,
        })
    }

    fn into_hit(self) -> HistorySearchHit {
        HistorySearchHit {
            seq: self.seq,
            id: MessageId::from(self.id),
            speaker_name: self.speaker_name,
            text: self.text,
            created_at: self.created_at,
        }
    }
}

/// The stored shape of one summary row.
struct SummaryRow {
    companion_id: String,
    up_to_message_id: String,
    up_to_message_seq: i64,
    summary_text: String,
    updated_at: String,
}

impl SummaryRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            companion_id: row.get("companion_id")?,
            up_to_message_id: row.get("up_to_message_id")?,
            up_to_message_seq: row.get("up_to_message_seq")?,
            summary_text: row.get("summary_text")?,
            updated_at: row.get("updated_at")?,
        })
    }

    fn into_record(self) -> SummaryRecord {
        SummaryRecord {
            companion_id: CompanionId::from(self.companion_id),
            up_to_message_id: MessageId::from(self.up_to_message_id),
            up_to_message_seq: self.up_to_message_seq,
            summary_text: self.summary_text,
            updated_at: self.updated_at,
        }
    }
}

/// Every column of one message row, under its `m` alias, so each page query
/// and the insert read the same one.
const MESSAGE_COLUMNS: &str = "m.seq, m.id, m.speaker_kind, m.companion_id, m.speaker_name,
    m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, m.text,
    m.attachments_json, m.interrupted, m.internal_tool_json, m.created_at,
    t.cause_kind, t.cause_label";

/// One page of a companion's timeline, reading forward from `?2`.
const TIMELINE_FORWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id,
        m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, m.text,
        m.attachments_json, m.interrupted, m.internal_tool_json, m.created_at,
        t.cause_kind, t.cause_label
    FROM companion_timeline ct
    JOIN messages m ON m.id = ct.message_id
    LEFT JOIN turns t ON t.id = m.turn_id
    WHERE ct.companion_id = ?1 AND m.seq > ?2 ORDER BY m.seq ASC LIMIT ?3";

/// One page of a companion's timeline, reading backward from `?2`.
const TIMELINE_BACKWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id,
        m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, m.text,
        m.attachments_json, m.interrupted, m.internal_tool_json, m.created_at,
        t.cause_kind, t.cause_label
    FROM companion_timeline ct
    JOIN messages m ON m.id = ct.message_id
    LEFT JOIN turns t ON t.id = m.turn_id
    WHERE ct.companion_id = ?1 AND m.seq < ?2 ORDER BY m.seq DESC LIMIT ?3";

/// One page of the master log, reading forward from `?1`.
const MASTER_FORWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id,
        m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, m.text,
        m.attachments_json, m.interrupted, m.internal_tool_json, m.created_at,
        t.cause_kind, t.cause_label
    FROM messages m
    LEFT JOIN turns t ON t.id = m.turn_id
    WHERE m.seq > ?1 ORDER BY m.seq ASC LIMIT ?2";

/// One page of the master log, reading backward from `?1`.
const MASTER_BACKWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id,
        m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, m.text,
        m.attachments_json, m.interrupted, m.internal_tool_json, m.created_at,
        t.cause_kind, t.cause_label
    FROM messages m
    LEFT JOIN turns t ON t.id = m.turn_id
    WHERE m.seq < ?1 ORDER BY m.seq DESC LIMIT ?2";

/// The full-text search over one companion's timeline, newest first.
const SEARCH_TIMELINE: &str = "SELECT m.seq, m.id, m.speaker_name, m.text, m.created_at
    FROM messages_fts
    JOIN messages m ON m.id = messages_fts.message_id
    JOIN companion_timeline ct ON ct.message_id = m.id AND ct.companion_id = ?1
    WHERE messages_fts MATCH ?2
    ORDER BY m.seq DESC LIMIT ?3";

fn speaker_kind_to_db(kind: SpeakerKind) -> &'static str {
    match kind {
        SpeakerKind::User => "user",
        SpeakerKind::Companion => "companion",
        SpeakerKind::System => "system",
    }
}

fn speaker_kind_from_db(value: &str) -> Result<SpeakerKind> {
    match value {
        "user" => Ok(SpeakerKind::User),
        "companion" => Ok(SpeakerKind::Companion),
        "system" => Ok(SpeakerKind::System),
        found => Err(other(anyhow::anyhow!("unknown speaker kind {found:?}"))),
    }
}

impl CoreStore {
    /// Appends one message to the master log, the search index, and every
    /// witness's timeline in a single transaction, so a message is never
    /// half-visible.
    pub async fn append_message(
        &self,
        msg: &NewMessage,
        witnesses: &[CompanionId],
    ) -> Result<StoredMessage> {
        let msg = msg.clone();
        let witness_ids = witnesses.to_vec();
        let inserted = witness_ids.clone();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let row = append_stored_message(&tx, &msg, &inserted)?;
            tx.commit()?;
            Ok(row)
        })
        .await
    }

    /// Whether the person's words for one utterance are stored, so a resend of
    /// the same sentence is accepted without running again.
    pub async fn has_user_utterance(&self, utterance_id: &UtteranceId) -> Result<bool> {
        let id = utterance_id.as_str().to_owned();
        let found = self
            .read(move |connection| {
                let seq = optional_query(
                    connection,
                    "SELECT seq FROM messages
                     WHERE origin_utterance_id = ?1 AND speaker_kind = 'user' LIMIT 1",
                    params![id],
                    |row| row.get::<_, i64>("seq"),
                )?;
                Ok(seq.is_some())
            })
            .await?;
        Ok(found)
    }

    /// The stored sequence position of one message id, when it exists.
    pub async fn message_seq(&self, message_id: &MessageId) -> Result<Option<i64>> {
        let id = message_id.clone();
        self.read(move |connection| {
            let seq = optional_query(
                connection,
                "SELECT seq FROM messages WHERE id = ?1",
                params![id.as_str()],
                |row| row.get::<_, i64>("seq"),
            )?;
            Ok(seq)
        })
        .await
    }

    /// One page of a companion's timeline, or of the user-view master log
    /// when `companion_id` is `None`.
    ///
    /// `after_seq` reads forward (reconnect catch-up); otherwise the page
    /// reads backward from `before_seq`, or from the newest message when
    /// that is `None`. Either way the page is returned oldest first, and
    /// internal tool payloads stay in `internal_tool_json`, separate from
    /// the visible `text`.
    pub async fn list_history(
        &self,
        companion_id: Option<&CompanionId>,
        before_seq: Option<i64>,
        after_seq: Option<i64>,
        limit: u32,
    ) -> Result<HistoryPage> {
        let limit = i64::from(limit.clamp(1, 500));
        let forward = after_seq.is_some();
        // A backward page without `before_seq` starts past the newest message.
        let seq = after_seq.or(before_seq).unwrap_or(i64::MAX);
        let companion = companion_id.cloned();
        self.read(move |connection| {
            let rows = page_rows(connection, companion.as_ref(), seq, forward, limit + 1)?;
            let latest = latest_message_id(connection, companion.as_ref())?;
            finish_page(connection, rows, limit, forward, latest)
        })
        .await
    }

    /// Full-text search over one companion's timeline, newest first.
    ///
    /// The index and the query both use the Japanese unigram/bigram
    /// tokenization, so one- and two-character Japanese words match. Only rows
    /// still present in `companion_timeline` join, and the hit carries the
    /// original `messages.text`.
    pub async fn search_companion_history(
        &self,
        companion_id: &CompanionId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<HistorySearchHit>> {
        let limit = i64::from(limit.clamp(1, 100));
        let Some(tokens) = tokenize_for_query(query) else {
            return Ok(Vec::new());
        };
        let companion = companion_id.clone();
        self.read(move |connection| {
            let mut statement = connection.prepare(SEARCH_TIMELINE)?;
            let rows = statement
                .query_map(
                    params![companion.as_str(), tokens, limit],
                    SearchRow::from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.into_iter().map(SearchRow::into_hit).collect())
        })
        .await
    }

    /// The summary one companion's history is currently folded into.
    pub async fn get_summary(&self, companion_id: &CompanionId) -> Result<Option<SummaryRecord>> {
        let companion = companion_id.clone();
        let row = self
            .read(move |connection| {
                optional_query(
                    connection,
                    "SELECT companion_id, up_to_message_id, up_to_message_seq, summary_text,
                         updated_at
                     FROM companion_summaries WHERE companion_id = ?1",
                    params![companion.as_str()],
                    SummaryRow::from_row,
                )
            })
            .await?;
        Ok(row.map(SummaryRow::into_record))
    }

    /// Saves the summary one companion's history is folded into, replacing
    /// any earlier one. Fails with [`StoreError::NotFound`] when the
    /// companion no longer exists: `erase_conversation_history` and
    /// `delete_companion` cancel a computed summary by removing the
    /// companion's data, so no generation check is needed here.
    pub async fn save_summary(&self, update: &SummaryUpdate) -> Result<()> {
        let update = update.clone();
        self.write(move |connection| {
            let saved = connection.execute(
                "INSERT INTO companion_summaries
                     (companion_id, up_to_message_id, up_to_message_seq, summary_text,
                      updated_at)
                 SELECT ?1, ?2, ?3, ?4, ?5
                 WHERE EXISTS (SELECT 1 FROM companions WHERE id = ?1)
                 ON CONFLICT (companion_id) DO UPDATE SET
                   up_to_message_id = excluded.up_to_message_id,
                   up_to_message_seq = excluded.up_to_message_seq,
                   summary_text = excluded.summary_text,
                   updated_at = excluded.updated_at",
                params![
                    update.companion_id.as_str(),
                    update.up_to_message_id.as_str(),
                    update.up_to_message_seq,
                    update.summary_text,
                    update.updated_at,
                ],
            )?;
            if saved == 0 {
                return Err(StoreError::NotFound(format!(
                    "companion {}",
                    update.companion_id.as_str()
                )));
            }
            Ok(())
        })
        .await
    }

    /// Retracts a failed turn's trailing message: deletes `message_id` from
    /// `companion_id`'s timeline and, when no other companion's timeline
    /// references it any more, from the master log and the search index too.
    ///
    /// Only the companion's trailing (newest) message can be retracted, so a
    /// failed turn never rewrites history behind later messages. Returns
    /// `Ok(false)` when the message is not the companion's newest timeline
    /// message (or not in its timeline at all), and `Ok(true)` when it was
    /// retracted.
    pub async fn delete_message_if_trailing(
        &self,
        companion_id: &CompanionId,
        message_id: &MessageId,
    ) -> Result<bool> {
        let companion = companion_id.clone();
        let message = message_id.clone();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let retracted = retract_trailing_message(&tx, &companion, &message)?;
            tx.commit()?;
            Ok(retracted)
        })
        .await
    }

    /// Erases conversation data and flushes the WAL, so the erased text
    /// leaves the filesystem too.
    ///
    /// With `companion_id` set, only that companion's timelines, summary,
    /// turns (with their steps), work sessions, interactions, inbox and
    /// conversation-class index rows go, plus the messages no other companion
    /// references any more. With `None`, all conversation data goes, including
    /// every plugin's `conversation`-class KV and index rows.
    /// `settings`-class rows, `records`, `companions` and `model_usage` are
    /// kept either way. Plugin KV has no companion column, so a
    /// single-companion erasure leaves it to the plugins' own erasure hooks.
    pub async fn erase_conversation_history(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Result<()> {
        let companion = companion_id.cloned();
        self.write(move |connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match companion.as_ref() {
                Some(id) => erase_one_companion(&tx, id)?,
                None => erase_all_conversations(&tx)?,
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
        // No cached vector may outlive the rows it was read from.
        self.vectors().clear();
        self.flush_erasure().await
    }
}

/// Inserts one message with its witnesses, answering it as stored, for the
/// callers that write it inside a transaction of their own.
pub(crate) fn append_stored_message(
    connection: &Connection,
    msg: &NewMessage,
    witnesses: &[CompanionId],
) -> Result<StoredMessage> {
    insert_message(connection, msg, witnesses)?.into_stored(witnesses.to_vec())
}

/// Inserts one message, its search tokens, and its witness rows.
fn insert_message(
    connection: &Connection,
    msg: &NewMessage,
    witnesses: &[CompanionId],
) -> Result<MessageRow> {
    connection.execute(
        "INSERT INTO messages (id, speaker_kind, companion_id, speaker_name, turn_id,
             origin_utterance_id, origin_client_id, input, text, attachments_json,
             interrupted, internal_tool_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            msg.id.as_str(),
            speaker_kind_to_db(msg.speaker_kind),
            msg.companion_id.as_ref().map(CompanionId::as_str),
            msg.speaker_name,
            msg.turn_id.as_ref().map(TurnId::as_str),
            msg.origin_utterance_id.as_ref().map(UtteranceId::as_str),
            msg.origin_client_id.as_ref().map(ClientId::as_str),
            msg.input,
            msg.text,
            msg.attachments_json,
            msg.interrupted,
            msg.internal_tool_json,
            msg.created_at,
        ],
    )?;
    let tokens = tokenize_columns(&msg.text);
    connection.execute(
        "INSERT INTO messages_fts (message_id, unigrams, bigrams) VALUES (?1, ?2, ?3)",
        params![msg.id.as_str(), tokens.unigrams, tokens.bigrams],
    )?;
    let row = optional_query(
        connection,
        &format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages m LEFT JOIN turns t ON t.id = m.turn_id WHERE m.id = ?1"
        ),
        params![msg.id.as_str()],
        MessageRow::from_row,
    )?
    .ok_or_else(|| {
        other(anyhow::anyhow!(
            "message {} was not stored",
            msg.id.as_str()
        ))
    })?;
    for witness in witnesses {
        connection.execute(
            "INSERT INTO companion_timeline (companion_id, message_id, message_seq, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![witness.as_str(), msg.id.as_str(), row.seq, msg.created_at],
        )?;
    }
    Ok(row)
}

/// The rows of one page, `limit` included, in the read direction.
fn page_rows(
    connection: &Connection,
    companion_id: Option<&CompanionId>,
    seq: i64,
    forward: bool,
    limit: i64,
) -> Result<Vec<MessageRow>> {
    let (sql, companion) = match (companion_id, forward) {
        (Some(id), true) => (TIMELINE_FORWARD, Some(id.as_str())),
        (Some(id), false) => (TIMELINE_BACKWARD, Some(id.as_str())),
        (None, true) => (MASTER_FORWARD, None),
        (None, false) => (MASTER_BACKWARD, None),
    };
    let mut statement = connection.prepare(sql)?;
    let rows = match companion {
        Some(companion) => statement
            .query_map(params![companion, seq, limit], MessageRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => statement
            .query_map(params![seq, limit], MessageRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    Ok(rows)
}

/// The newest message id of the filtered log, when it has any message.
fn latest_message_id(
    connection: &Connection,
    companion_id: Option<&CompanionId>,
) -> Result<Option<MessageId>> {
    let id = match companion_id {
        Some(id) => optional_query(
            connection,
            "SELECT m.id FROM companion_timeline ct JOIN messages m ON m.id = ct.message_id
             WHERE ct.companion_id = ?1 ORDER BY m.seq DESC LIMIT 1",
            params![id.as_str()],
            |row| row.get::<_, String>("id"),
        )?,
        None => optional_query(
            connection,
            "SELECT id FROM messages ORDER BY seq DESC LIMIT 1",
            [],
            |row| row.get::<_, String>("id"),
        )?,
    };
    Ok(id.map(MessageId::from))
}

/// Turns raw page rows into a page: applies the limit, restores oldest-first
/// order, and loads each message's witnesses.
fn finish_page(
    connection: &Connection,
    mut rows: Vec<MessageRow>,
    limit: i64,
    forward: bool,
    latest_message_id: Option<MessageId>,
) -> Result<HistoryPage> {
    let has_more = rows.len() as i64 > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    if !forward {
        rows.reverse();
    }
    let witnesses = load_witnesses(connection, &rows)?;
    let messages = rows
        .into_iter()
        .map(|row| {
            let witnessed = witnesses.get(&row.id).cloned().unwrap_or_default();
            row.into_stored(witnessed)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(HistoryPage {
        messages,
        has_more,
        latest_message_id,
    })
}

/// The witnesses of the given messages, one query for the whole page.
fn load_witnesses(
    connection: &Connection,
    rows: &[MessageRow],
) -> Result<HashMap<String, Vec<CompanionId>>> {
    let mut witnesses: HashMap<String, Vec<CompanionId>> = HashMap::new();
    if rows.is_empty() {
        return Ok(witnesses);
    }
    let sql = format!(
        "SELECT message_id, companion_id FROM companion_timeline
         WHERE message_id IN ({}) ORDER BY companion_id",
        placeholders_from(1, rows.len())
    );
    let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    let pairs = {
        let mut statement = connection.prepare(&sql)?;
        statement
            .query_map(params_from_iter(ids), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (message_id, companion_id) in pairs {
        witnesses
            .entry(message_id)
            .or_default()
            .push(CompanionId::from(companion_id));
    }
    Ok(witnesses)
}

/// Retracts one message when it is the companion's newest, and reports whether
/// it did.
pub(crate) fn retract_trailing_message(
    connection: &Connection,
    companion_id: &CompanionId,
    message_id: &MessageId,
) -> Result<bool> {
    let id = companion_id.as_str();
    let mid = message_id.as_str();
    let trailing = optional_query(
        connection,
        "SELECT EXISTS (
             SELECT 1 FROM companion_timeline ct
             WHERE ct.companion_id = ?1 AND ct.message_id = ?2
               AND NOT EXISTS (SELECT 1 FROM companion_timeline newer
                   WHERE newer.companion_id = ?1 AND newer.message_seq > ct.message_seq))",
        params![id, mid],
        |row| row.get::<_, i64>(0),
    )?
    .unwrap_or_default();
    if trailing == 0 {
        return Ok(false);
    }
    connection.execute(
        "DELETE FROM companion_timeline WHERE companion_id = ?1 AND message_id = ?2",
        params![id, mid],
    )?;
    let shared = optional_query(
        connection,
        "SELECT EXISTS (SELECT 1 FROM companion_timeline WHERE message_id = ?1)",
        params![mid],
        |row| row.get::<_, i64>(0),
    )?
    .unwrap_or_default();
    if shared == 0 {
        connection.execute(
            "DELETE FROM messages_fts WHERE message_id = ?1",
            params![mid],
        )?;
        connection.execute("DELETE FROM messages WHERE id = ?1", params![mid])?;
    }
    Ok(true)
}

/// Erases every companion's conversation data, keeping settings, records,
/// companions and usage.
fn erase_all_conversations(connection: &Connection) -> Result<()> {
    // `messages` takes every timeline row through the foreign key cascade;
    // `turns` takes its steps; `work_sessions` takes its runs.
    for table in [
        "messages_fts",
        "messages",
        "companion_summaries",
        "turns",
        "work_sessions",
        "interactions",
        "inbox",
    ] {
        // The table names are this crate's own constants, never user data.
        connection.execute(&format!("DELETE FROM {table}"), [])?;
    }
    connection.execute(
        "DELETE FROM plugin_kv WHERE data_class = ?1",
        params![DATA_CLASS_CONVERSATION],
    )?;
    plugin_index::erase_conversation_rows(connection, None)?;
    Ok(())
}

/// A message belongs to `?1` when that companion authored or witnessed it,
/// and to no one else when no other companion's timeline references it.
const MINES_MESSAGES: &str = "SELECT m.id FROM messages m WHERE (
        m.companion_id = ?1
        OR EXISTS (SELECT 1 FROM companion_timeline ct
            WHERE ct.message_id = m.id AND ct.companion_id = ?1)
    ) AND NOT EXISTS (SELECT 1 FROM companion_timeline ct
        WHERE ct.message_id = m.id AND ct.companion_id <> ?1)";

/// Erases one companion's conversation data, keeping everything other
/// companions still reference.
fn erase_one_companion(connection: &Connection, companion_id: &CompanionId) -> Result<()> {
    let id = companion_id.as_str();
    connection.execute(
        &format!("DELETE FROM messages_fts WHERE message_id IN ({MINES_MESSAGES})"),
        params![id],
    )?;
    connection.execute(
        &format!("DELETE FROM messages WHERE id IN ({MINES_MESSAGES})"),
        params![id],
    )?;
    for table in [
        "companion_timeline",
        "companion_summaries",
        "turns",
        "work_sessions",
        "interactions",
        "inbox",
    ] {
        // The table names are this crate's own constants, never user data.
        connection.execute(
            &format!("DELETE FROM {table} WHERE companion_id = ?1"),
            params![id],
        )?;
    }
    plugin_index::erase_conversation_rows(connection, Some(companion_id))?;
    Ok(())
}

/// Rewrites the message search index from the stored text when it does not
/// cover every message, e.g. after the tokenizer changed or a migration
/// recreated the index table.
pub(crate) fn rebuild_message_index_if_needed(connection: &mut Connection) -> Result<()> {
    let messages = count_rows(connection, "messages")?;
    let indexed = count_rows(connection, "messages_fts")?;
    if messages == indexed {
        return Ok(());
    }
    tracing::info!(messages, indexed, "rebuilding the message search index");
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM messages_fts", [])?;
    let stored = {
        let mut statement = tx.prepare("SELECT id, text FROM messages ORDER BY seq")?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, text) in stored {
        let tokens = tokenize_columns(&text);
        tx.execute(
            "INSERT INTO messages_fts (message_id, unigrams, bigrams) VALUES (?1, ?2, ?3)",
            params![id, tokens.unigrams, tokens.bigrams],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// How many rows one of this crate's own tables holds.
fn count_rows(connection: &Connection, table: &str) -> Result<i64> {
    let count = connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(count)
}

#[cfg(test)]
mod phrase_search_tests {
    use super::*;
    use crate::companions::NewCompanion;
    use ene_domain::types::Profile;

    const TEST_NOW: &str = "2026-01-01T00:00:00Z";

    #[tokio::test]
    async fn phrase_search_rejects_separated_bigram_false_positives() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let ene = CompanionId::from("ene");
        store
            .put_companion(
                0,
                &NewCompanion {
                    id: ene.clone(),
                    avatar_sha256: None,
                    profile: Profile {
                        name: "ene".to_owned(),
                        persona: String::new(),
                        speech: String::new(),
                        facets: Vec::new(),
                        examples: Vec::new(),
                        background: Vec::new(),
                        expressions: Vec::new(),
                    },
                    voices_json: "[]".to_owned(),
                },
                TEST_NOW,
            )
            .await?;
        for text in ["東京に行った。北京駅に着いた。", "東京駅に着いた。"] {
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
                        created_at: TEST_NOW.to_owned(),
                    },
                    std::slice::from_ref(&ene),
                )
                .await?;
        }
        let hits = store.search_companion_history(&ene, "東京駅", 10).await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "東京駅に着いた。");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companions::NewCompanion;
    use crate::plugin_index::PluginIndexDoc;
    use crate::plugin_kv::{DATA_CLASS_CONVERSATION, DATA_CLASS_SETTINGS};
    use crate::turns::{NewTurn, NewTurnStep, TurnStepKind};
    use crate::usage::UsageIncrement;
    use crate::work::{
        INTERACTION_STATUS_PENDING, InteractionRecord, NewInboxItem, RUN_STATUS_RUNNING,
        RunOutcome, WorkRunRecord, WorkSessionRecord,
    };
    use ene_domain::id::{ConnectionId, InteractionId, PluginId, WorkRunId, WorkSessionId};
    use ene_domain::types::{Modality, Profile, WorkOrigin};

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

    fn message(text: &str, author: Option<&str>) -> NewMessage {
        NewMessage {
            id: MessageId::new_uuid(),
            speaker_kind: if author.is_some() {
                SpeakerKind::Companion
            } else {
                SpeakerKind::User
            },
            companion_id: author.map(CompanionId::from),
            speaker_name: author.unwrap_or("user").to_owned(),
            turn_id: None,
            origin_utterance_id: None,
            origin_client_id: None,
            input: None,
            text: text.to_owned(),
            attachments_json: "[]".to_owned(),
            interrupted: false,
            internal_tool_json: None,
            created_at: NOW.to_owned(),
        }
    }

    async fn say(store: &CoreStore, text: &str, witnesses: &[&str]) -> Result<StoredMessage> {
        let witnesses: Vec<CompanionId> = witnesses.iter().map(|w| CompanionId::from(*w)).collect();
        store.append_message(&message(text, None), &witnesses).await
    }

    async fn make_session(store: &CoreStore, id: &str, companion: &str) -> Result<()> {
        store
            .put_work_session(&WorkSessionRecord {
                id: WorkSessionId::from(id),
                companion_id: CompanionId::from(companion),
                goal: "goal".to_owned(),
                origin: WorkOrigin::User,
                status: "active".to_owned(),
                harness_plugin_id: PluginId::from("ene.work"),
                harness_state_json: None,
                created_at: NOW.to_owned(),
                updated_at: NOW.to_owned(),
            })
            .await
    }

    async fn make_run(store: &CoreStore, id: &str, session: &str) -> Result<()> {
        store
            .put_work_run(&WorkRunRecord {
                id: WorkRunId::from(id),
                session_id: WorkSessionId::from(session),
                instruction: "do it".to_owned(),
                status: RUN_STATUS_RUNNING.to_owned(),
                result_text: None,
                checkpoint_json: None,
                started_at: NOW.to_owned(),
                finished_at: None,
            })
            .await
    }

    /// A turn of `companion` whose response step holds reasoning text.
    async fn make_turn(store: &CoreStore, id: &str, companion: &str) -> Result<()> {
        store
            .create_turn(&NewTurn {
                id: TurnId::from(id),
                companion_id: CompanionId::from(companion),
                cause_kind: "user_message".to_owned(),
                cause_label: None,
                cause_text: None,
                utterance_id: None,
                client_id: None,
                message: None,
                local_only: false,
                input_json: "[]".to_owned(),
                state: "thinking".to_owned(),
                started_at: NOW.to_owned(),
            })
            .await?;
        store
            .append_turn_step(&NewTurnStep {
                turn_id: TurnId::from(id),
                position: 1,
                kind: TurnStepKind::Response,
                parts_json: "[{\"type\":\"reasoning\",\"text\":\"secret reasoning\"}]".to_owned(),
                connection_id: Some(ConnectionId::from("conn")),
                model: Some("model".to_owned()),
            })
            .await
    }

    #[tokio::test]
    async fn a_companion_timeline_and_the_master_log_read_differently() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        let first = say(&store, "hello everyone", &["ene", "mio"]).await?;
        let second = say(&store, "hello ene", &["ene"]).await?;
        let third = store
            .append_message(
                &message("ene answers", Some("ene")),
                &[CompanionId::from("ene")],
            )
            .await?;

        // The companion timeline holds only its own messages, oldest first.
        let ene = store
            .list_history(Some(&CompanionId::from("ene")), None, None, 10)
            .await?;
        assert_eq!(ene.messages.len(), 3);
        assert_eq!(ene.messages[0].id, first.id);
        assert_eq!(ene.messages[2].id, third.id);
        assert!(!ene.has_more);
        assert_eq!(ene.latest_message_id, Some(third.id.clone()));
        let mio = store
            .list_history(Some(&CompanionId::from("mio")), None, None, 10)
            .await?;
        assert_eq!(mio.messages.len(), 1);
        assert_eq!(mio.messages[0].id, first.id);

        // The master log holds every message with its witnesses.
        let master = store.list_history(None, None, None, 10).await?;
        assert_eq!(master.messages.len(), 3);
        assert_eq!(
            master.messages[0].witness_companion_ids,
            vec![CompanionId::from("ene"), CompanionId::from("mio")]
        );
        assert_eq!(
            master.messages[1].witness_companion_ids,
            vec![CompanionId::from("ene")]
        );
        assert_eq!(master.messages[2].speaker_kind, SpeakerKind::Companion);
        assert_eq!(
            master.messages[2].companion_id,
            Some(CompanionId::from("ene"))
        );

        // Backward pagination walks to older pages.
        let page = store.list_history(None, Some(third.seq), None, 1).await?;
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].id, second.id);
        assert!(page.has_more);
        let oldest = store.list_history(None, Some(second.seq), None, 1).await?;
        assert_eq!(oldest.messages.len(), 1);
        assert_eq!(oldest.messages[0].id, first.id);
        assert!(!oldest.has_more);
        // Forward catch-up reads what arrived after a seq.
        let catch_up = store.list_history(None, None, Some(first.seq), 10).await?;
        assert_eq!(catch_up.messages.len(), 2);
        assert_eq!(catch_up.messages[0].id, second.id);
        assert!(!catch_up.has_more);
        // A limited forward page reports that more follows.
        let limited = store.list_history(None, None, Some(first.seq), 1).await?;
        assert_eq!(limited.messages.len(), 1);
        assert!(limited.has_more);
        Ok(())
    }

    #[tokio::test]
    async fn a_message_roundtrips_with_every_column() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        let mut msg = message("こんにちは", Some("ene"));
        msg.turn_id = Some(TurnId::from("t1"));
        msg.origin_utterance_id = Some(UtteranceId::from("u1"));
        msg.origin_client_id = Some(ClientId::from("desktop"));
        msg.input = Some("voice".to_owned());
        msg.attachments_json = "[{\"blob\":\"b1\"}]".to_owned();
        msg.interrupted = true;
        msg.internal_tool_json = Some("{\"tool\":\"shell\"}".to_owned());
        let stored = store
            .append_message(&msg, &[CompanionId::from("ene")])
            .await?;
        assert_eq!(stored.text, "こんにちは");
        assert_eq!(stored.input.as_deref(), Some("voice"));
        assert_eq!(stored.attachments_json, "[{\"blob\":\"b1\"}]");
        assert!(stored.interrupted);
        assert_eq!(stored.turn_id, Some(TurnId::from("t1")));
        assert_eq!(stored.origin_utterance_id, Some(UtteranceId::from("u1")));
        assert_eq!(stored.origin_client_id, Some(ClientId::from("desktop")));
        assert_eq!(
            stored.internal_tool_json.as_deref(),
            Some("{\"tool\":\"shell\"}")
        );
        assert_eq!(store.message_seq(&stored.id).await?, Some(stored.seq));
        // Only the person's own utterance makes an utterance id known.
        assert!(!store.has_user_utterance(&UtteranceId::from("u1")).await?);
        let mut user = message("予定を確認した", None);
        user.origin_utterance_id = Some(UtteranceId::from("u1"));
        store
            .append_message(&user, &[CompanionId::from("ene")])
            .await?;
        assert!(store.has_user_utterance(&UtteranceId::from("u1")).await?);
        assert!(!store.has_user_utterance(&UtteranceId::from("u2")).await?);
        Ok(())
    }

    #[tokio::test]
    async fn search_finds_text_only_within_a_companions_timeline() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        let hidden = say(&store, "the secret plan is hidden", &["ene"]).await?;
        say(&store, "an ordinary message", &["ene", "mio"]).await?;
        let japanese = say(&store, "明日の予定を確認した", &["ene"]).await?;

        // A whole English word matches, in any case.
        let hits = store
            .search_companion_history(&CompanionId::from("ene"), "secret plan", 10)
            .await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, hidden.id);
        assert_eq!(hits[0].text, "the secret plan is hidden");
        assert_eq!(
            store
                .search_companion_history(&CompanionId::from("ene"), "SECRET", 10)
                .await?
                .len(),
            1
        );
        // One- and two-character Japanese words are indexed, so they match.
        for query in ["猫", "予定", "明日", "予定を確"] {
            let expected = if query == "猫" { 0 } else { 1 };
            assert_eq!(
                store
                    .search_companion_history(&CompanionId::from("ene"), query, 10)
                    .await?
                    .len(),
                expected,
                "query {query}"
            );
        }
        let hits = store
            .search_companion_history(&CompanionId::from("ene"), "予定", 10)
            .await?;
        assert_eq!(hits[0].id, japanese.id);
        // A query with nothing to look for finds nothing.
        assert_eq!(
            store
                .search_companion_history(&CompanionId::from("ene"), " 、。", 10)
                .await?
                .len(),
            0
        );
        // Search never leaves the companion's own timeline.
        assert_eq!(
            store
                .search_companion_history(&CompanionId::from("mio"), "secret", 10)
                .await?
                .len(),
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_the_trailing_message_can_be_retracted() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        let first = say(&store, "first message", &["ene"]).await?;
        let second = say(&store, "second message", &["ene"]).await?;
        let shared = say(&store, "shared message", &["ene", "mio"]).await?;

        // A message behind the trailing one stays.
        assert!(
            !store
                .delete_message_if_trailing(&CompanionId::from("ene"), &first.id)
                .await?
        );
        // The trailing message shared with another companion leaves only
        // this companion's timeline.
        assert!(
            store
                .delete_message_if_trailing(&CompanionId::from("ene"), &shared.id)
                .await?
        );
        assert_eq!(
            store
                .list_history(Some(&CompanionId::from("ene")), None, None, 10)
                .await?
                .messages
                .len(),
            2
        );
        assert_eq!(
            store
                .list_history(Some(&CompanionId::from("mio")), None, None, 10)
                .await?
                .messages
                .len(),
            1
        );
        // It stays in the master log while mio still witnesses it.
        assert_eq!(
            store
                .list_history(None, None, None, 10)
                .await?
                .messages
                .len(),
            3
        );
        // The now-trailing message no other companion witnesses leaves the
        // master log and the search index too.
        assert!(
            store
                .delete_message_if_trailing(&CompanionId::from("ene"), &second.id)
                .await?
        );
        assert_eq!(
            store
                .list_history(None, None, None, 10)
                .await?
                .messages
                .len(),
            2
        );
        assert_eq!(
            store
                .search_companion_history(&CompanionId::from("ene"), "second", 10)
                .await?
                .len(),
            0
        );
        // Retracting twice, or a message outside the timeline, does nothing.
        assert!(
            !store
                .delete_message_if_trailing(&CompanionId::from("ene"), &second.id)
                .await?
        );
        assert!(
            !store
                .delete_message_if_trailing(&CompanionId::from("mio"), &first.id)
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_summary_saves_only_for_an_existing_companion() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        let first = say(&store, "first message", &["ene"]).await?;
        let second = say(&store, "second message", &["ene"]).await?;
        let update = SummaryUpdate {
            companion_id: CompanionId::from("ene"),
            up_to_message_id: second.id.clone(),
            up_to_message_seq: second.seq,
            summary_text: "two messages".to_owned(),
            updated_at: NOW.to_owned(),
        };
        store.save_summary(&update).await?;
        let summary = store
            .get_summary(&CompanionId::from("ene"))
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("summary missing")))?;
        assert_eq!(summary.up_to_message_id, second.id);
        assert_eq!(summary.summary_text, "two messages");

        // Saving again replaces the earlier summary.
        let newer = SummaryUpdate {
            up_to_message_id: first.id.clone(),
            up_to_message_seq: first.seq,
            summary_text: "one message".to_owned(),
            ..update.clone()
        };
        store.save_summary(&newer).await?;
        let summary = store
            .get_summary(&CompanionId::from("ene"))
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("summary missing")))?;
        assert_eq!(summary.up_to_message_id, first.id);

        // A summary for a companion that no longer exists is refused.
        let gone = SummaryUpdate {
            companion_id: CompanionId::from("ghost"),
            ..update.clone()
        };
        assert!(matches!(
            store.save_summary(&gone).await,
            Err(StoreError::NotFound(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn finishing_a_run_feeds_the_inbox() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_session(&store, "s1", "ene").await?;
        make_run(&store, "r1", "s1").await?;
        store
            .finish_work_run_and_enqueue_inbox(
                &WorkRunId::from("r1"),
                &RunOutcome {
                    status: "succeeded".to_owned(),
                    result_text: Some("done".to_owned()),
                },
                &NewInboxItem {
                    id: "i1".to_owned(),
                    companion_id: CompanionId::from("ene"),
                    kind: "run_finished".to_owned(),
                    payload_json: "{\"run\":\"r1\"}".to_owned(),
                    ttl_at: None,
                },
                NOW,
            )
            .await?;
        assert_eq!(store.list_inbox(&CompanionId::from("ene")).await?.len(), 1);
        Ok(())
    }

    /// The fixture both erasure tests share: two companions, a shared and an
    /// exclusive message, a turn with reasoning steps each, plugin KV and
    /// plugin index rows of both classes, a record, usage, and one of every
    /// work row.
    async fn erasure_fixture(store: &CoreStore) -> Result<PluginId> {
        make_companion(store, "ene").await?;
        make_companion(store, "mio").await?;
        say(store, "shared secret text", &["ene", "mio"]).await?;
        say(store, "ene secret text", &["ene"]).await?;
        make_turn(store, "t1", "ene").await?;
        make_turn(store, "t2", "mio").await?;
        let plugin = PluginId::from("ene.memory");
        store
            .kv_set(&plugin, "mind", DATA_CLASS_CONVERSATION, "{}", NOW)
            .await?;
        store
            .kv_set(&plugin, "volume", DATA_CLASS_SETTINGS, "3", NOW)
            .await?;
        store
            .put_plugin_index(
                &plugin,
                &PluginIndexDoc::new("memory-1", "ene secret text")
                    .of_companion(&CompanionId::from("ene")),
                NOW,
            )
            .await?;
        store
            .put_plugin_index(
                &plugin,
                &PluginIndexDoc::new("shared-1", "shared secret text")
                    .of_companion(&CompanionId::from("mio")),
                NOW,
            )
            .await?;
        store
            .put_plugin_index(
                &plugin,
                &PluginIndexDoc::new("setting", "3").as_setting(),
                NOW,
            )
            .await?;
        store
            .put_record("policy", "one", 0, &"keep me", NOW)
            .await?;
        store
            .record_usage(&UsageIncrement {
                day: "2026-01-01".to_owned(),
                slot: "head".to_owned(),
                companion_id: CompanionId::from("ene"),
                connection_id: ConnectionId::from("conn"),
                model_id: "model".to_owned(),
                modality: Modality::Language,
                calls: 1,
                unknown_calls: 0,
                input_tokens: 10,
                cached_input_tokens: 0,
                output_tokens: 5,
                audio_seconds: 0.0,
                tts_characters: 0,
                cost_usd: None,
                cost_is_estimate: false,
            })
            .await?;
        make_session(store, "s1", "ene").await?;
        make_run(store, "r1", "s1").await?;
        store
            .put_interaction(&InteractionRecord {
                id: InteractionId::new_uuid(),
                companion_id: CompanionId::from("ene"),
                session_id: None,
                run_id: None,
                plugin_id: PluginId::from("ene.approval"),
                frozen_call_json: "{}".to_owned(),
                request_json: "{}".to_owned(),
                status: INTERACTION_STATUS_PENDING.to_owned(),
                created_at: NOW.to_owned(),
                expires_at: None,
            })
            .await?;
        store
            .enqueue_inbox_item(
                &NewInboxItem {
                    id: "i1".to_owned(),
                    companion_id: CompanionId::from("ene"),
                    kind: "note".to_owned(),
                    payload_json: "{}".to_owned(),
                    ttl_at: None,
                },
                NOW,
            )
            .await?;
        Ok(plugin)
    }

    #[tokio::test]
    async fn erasing_one_companion_keeps_what_others_reference() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let plugin = erasure_fixture(&store).await?;
        store
            .erase_conversation_history(Some(&CompanionId::from("ene")))
            .await?;
        // The shared message survives in the master log and mio's timeline.
        let master = store.list_history(None, None, None, 10).await?;
        assert_eq!(master.messages.len(), 1);
        assert_eq!(master.messages[0].text, "shared secret text");
        assert_eq!(
            store
                .list_history(Some(&CompanionId::from("ene")), None, None, 10)
                .await?
                .messages
                .len(),
            0
        );
        assert_eq!(
            store
                .list_history(Some(&CompanionId::from("mio")), None, None, 10)
                .await?
                .messages
                .len(),
            1
        );
        // The companion's own work rows and turns go with its history.
        assert_eq!(store.list_work_sessions(None).await?.len(), 0);
        assert_eq!(store.list_pending_interactions().await?.len(), 0);
        assert_eq!(store.list_inbox(&CompanionId::from("ene")).await?.len(), 0);
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("ene"), None)
                .await?
                .len(),
            0
        );
        // The other companion's turn survives with its steps.
        let mio_turns = store
            .list_turns_with_steps(&CompanionId::from("mio"), None)
            .await?;
        assert_eq!(mio_turns.len(), 1);
        assert_eq!(mio_turns[0].1.len(), 2);
        // The companion itself stays, and the erased text is gone even from
        // another companion's search.
        assert!(
            store
                .get_companion(&CompanionId::from("ene"))
                .await?
                .is_some()
        );
        assert_eq!(
            store
                .search_companion_history(&CompanionId::from("mio"), "ene secret", 10)
                .await?
                .len(),
            0
        );
        // The erased companion's index rows go, and its settings stay.
        assert!(store.get_plugin_index(&plugin, "memory-1").await?.is_none());
        assert!(store.get_plugin_index(&plugin, "shared-1").await?.is_some());
        assert!(store.get_plugin_index(&plugin, "setting").await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_full_erasure_keeps_settings_records_companions_and_usage() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let plugin = erasure_fixture(&store).await?;
        store.erase_conversation_history(None).await?;
        assert_eq!(
            store
                .list_history(None, None, None, 10)
                .await?
                .messages
                .len(),
            0
        );
        assert_eq!(store.list_work_sessions(None).await?.len(), 0);
        // Every turn and its steps go with the conversation data.
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("ene"), None)
                .await?
                .len(),
            0
        );
        assert_eq!(
            store
                .list_turns_with_steps(&CompanionId::from("mio"), None)
                .await?
                .len(),
            0
        );
        // Conversation-class KV and index rows go; settings, records,
        // companions and usage are kept.
        assert!(store.kv_get(&plugin, "mind").await?.is_none());
        assert!(store.kv_get(&plugin, "volume").await?.is_some());
        assert!(store.get_plugin_index(&plugin, "memory-1").await?.is_none());
        assert!(store.get_plugin_index(&plugin, "shared-1").await?.is_none());
        assert!(store.get_plugin_index(&plugin, "setting").await?.is_some());
        assert_eq!(
            store
                .search_plugin_index(
                    &plugin,
                    &crate::plugin_index::PluginIndexQuery::full_text("secret", 10)
                )
                .await?
                .len(),
            0
        );
        assert!(store.get_record::<String>("policy", "one").await?.is_some());
        assert_eq!(store.list_companions().await?.len(), 2);
        assert_eq!(store.query_usage(None, None).await?.len(), 1);
        Ok(())
    }
}
