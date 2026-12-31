//! The master message log, each companion's continuous timeline over it, the
//! sliding summaries, full-text search, trailing-message retraction and
//! conversation erasure.
//!
//! A message leaves a companion's timeline only by retraction (a failed turn's
//! trailing message) or by erasure; there is no forgetting flag on the message
//! itself.

use crate::db::japanese::{tokenize_columns, tokenize_for_query};
use crate::db::{
    CoreStore, EnumWords, Result, RowExt, StoreError, enum_column, enum_word, optional_query,
    other, placeholders_from, transaction,
};
use crate::plugin::index as plugin_index;
use crate::plugin::kv::DATA_CLASS_CONVERSATION;
use ene_domain::id::{ClientId, CompanionId, MessageId, TurnId, UtteranceId};
use ene_domain::types::SpeakerKind;
use rusqlite::{Connection, params, params_from_iter};
use std::collections::HashMap;

/// How a speaker is stored, which is also how it is read back.
const SPEAKERS: EnumWords<SpeakerKind> = &[
    ("user", SpeakerKind::User),
    ("companion", SpeakerKind::Companion),
    ("system", SpeakerKind::System),
];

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

/// The summary one companion's history is folded into, as it is saved and read.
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

/// Every column of one message row, with the cause of the turn that produced
/// it, so every page query and the insert read the same list.
const MESSAGE_COLUMNS: &str = "m.*, t.cause_kind, t.cause_label";

/// One page of one companion's timeline: `?1` the companion, `?2` the seq
/// bound and `?3` the limit.
fn timeline_page(forward: bool) -> String {
    let (comparison, order) = if forward { (">", "ASC") } else { ("<", "DESC") };
    format!(
        "SELECT {MESSAGE_COLUMNS} FROM companion_timeline ct
         JOIN messages m ON m.id = ct.message_id
         LEFT JOIN turns t ON t.id = m.turn_id
         WHERE ct.companion_id = ?1 AND m.seq {comparison} ?2
         ORDER BY m.seq {order} LIMIT ?3"
    )
}

/// One page of the master log: `?1` the seq bound and `?2` the limit.
fn master_page(forward: bool) -> String {
    let (comparison, order) = if forward { (">", "ASC") } else { ("<", "DESC") };
    format!(
        "SELECT {MESSAGE_COLUMNS} FROM messages m
         LEFT JOIN turns t ON t.id = m.turn_id
         WHERE m.seq {comparison} ?1 ORDER BY m.seq {order} LIMIT ?2"
    )
}

/// The full-text search over one companion's timeline, newest first.
const SEARCH_TIMELINE: &str = "SELECT m.seq, m.id, m.speaker_name, m.text, m.created_at
    FROM messages_fts
    JOIN messages m ON m.id = messages_fts.message_id
    JOIN companion_timeline ct ON ct.message_id = m.id AND ct.companion_id = ?1
    WHERE messages_fts MATCH ?2
    ORDER BY m.seq DESC LIMIT ?3";

/// One message row, with the witnesses filled in by the caller.
fn message_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage {
        seq: row.get("seq")?,
        id: MessageId::from(row.get::<_, String>("id")?),
        speaker_kind: enum_column(row, "speaker kind", "speaker_kind", SPEAKERS)?,
        companion_id: row.text("companion_id")?.map(CompanionId::from),
        speaker_name: row.get("speaker_name")?,
        turn_id: row.text("turn_id")?.map(TurnId::from),
        origin_utterance_id: row.text("origin_utterance_id")?.map(UtteranceId::from),
        origin_client_id: row.text("origin_client_id")?.map(ClientId::from),
        input: row.text("input")?,
        text: row.get("text")?,
        attachments_json: row.get("attachments_json")?,
        interrupted: row.get("interrupted")?,
        internal_tool_json: row.text("internal_tool_json")?,
        created_at: row.get("created_at")?,
        cause_kind: row.text("cause_kind")?,
        cause_label: row.text("cause_label")?,
        witness_companion_ids: Vec::new(),
    })
}

/// One search hit row.
fn hit_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistorySearchHit> {
    Ok(HistorySearchHit {
        seq: row.get("seq")?,
        id: MessageId::from(row.get::<_, String>("id")?),
        speaker_name: row.get("speaker_name")?,
        text: row.get("text")?,
        created_at: row.get("created_at")?,
    })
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
        let witnesses = witnesses.to_vec();
        self.write_tx(move |tx| append_stored_message(tx, &msg, &witnesses))
            .await
    }

    /// Whether the person's words for one utterance are stored, so a resend of
    /// the same sentence is accepted without running again.
    pub async fn has_user_utterance(&self, utterance_id: &UtteranceId) -> Result<bool> {
        let id = utterance_id.as_str().to_owned();
        self.read(move |connection| {
            let seq = optional_query(
                connection,
                "SELECT seq FROM messages
                 WHERE origin_utterance_id = ?1 AND speaker_kind = 'user' LIMIT 1",
                params![id],
                |row| row.get::<_, i64>("seq"),
            )?;
            Ok(seq.is_some())
        })
        .await
    }

    /// The stored sequence position of one message id, when it exists.
    pub async fn message_seq(&self, message_id: &MessageId) -> Result<Option<i64>> {
        let id = message_id.clone();
        self.read(move |connection| {
            optional_query(
                connection,
                "SELECT seq FROM messages WHERE id = ?1",
                params![id.as_str()],
                |row| row.get::<_, i64>("seq"),
            )
        })
        .await
    }

    /// One page of a companion's timeline, or of the master log when
    /// `companion_id` is `None`.
    ///
    /// `after_seq` reads forward (reconnect catch-up); otherwise the page reads
    /// backward from `before_seq`, or from the newest message when that is
    /// `None`. Either way the page is returned oldest first.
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
    /// tokenization, so one- and two-character words match. Only rows still
    /// present in `companion_timeline` join.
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
                .query_map(params![companion.as_str(), tokens, limit], hit_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// The summary one companion's history is currently folded into.
    pub async fn get_summary(&self, companion_id: &CompanionId) -> Result<Option<SummaryRecord>> {
        let companion = companion_id.clone();
        self.read(move |connection| {
            optional_query(
                connection,
                "SELECT companion_id, up_to_message_id, up_to_message_seq, summary_text,
                     updated_at
                 FROM companion_summaries WHERE companion_id = ?1",
                params![companion.as_str()],
                |row| {
                    Ok(SummaryRecord {
                        companion_id: CompanionId::from(row.get::<_, String>("companion_id")?),
                        up_to_message_id: MessageId::from(
                            row.get::<_, String>("up_to_message_id")?,
                        ),
                        up_to_message_seq: row.get("up_to_message_seq")?,
                        summary_text: row.get("summary_text")?,
                        updated_at: row.get("updated_at")?,
                    })
                },
            )
        })
        .await
    }

    /// Saves the summary one companion's history is folded into, replacing any
    /// earlier one. Fails with [`StoreError::NotFound`] when the last message it
    /// covers left the companion's timeline: an erase that commits while the
    /// summary is written must not get the erased words back.
    pub async fn save_summary(&self, summary: &SummaryRecord) -> Result<()> {
        let summary = summary.clone();
        self.write(move |connection| {
            let saved = connection.execute(
                "INSERT INTO companion_summaries
                     (companion_id, up_to_message_id, up_to_message_seq, summary_text,
                      updated_at)
                 SELECT ?1, ?2, ?3, ?4, ?5
                 WHERE EXISTS (SELECT 1 FROM companion_timeline
                               WHERE companion_id = ?1 AND message_id = ?2)
                 ON CONFLICT (companion_id) DO UPDATE SET
                   up_to_message_id = excluded.up_to_message_id,
                   up_to_message_seq = excluded.up_to_message_seq,
                   summary_text = excluded.summary_text,
                   updated_at = excluded.updated_at",
                params![
                    summary.companion_id.as_str(),
                    summary.up_to_message_id.as_str(),
                    summary.up_to_message_seq,
                    summary.summary_text,
                    summary.updated_at,
                ],
            )?;
            if saved == 0 {
                return Err(StoreError::NotFound(format!(
                    "message {} of companion {}",
                    summary.up_to_message_id, summary.companion_id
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
    /// Only the companion's newest message can be retracted, so a failed turn
    /// never rewrites history behind later messages. Answers whether it did.
    pub async fn delete_message_if_trailing(
        &self,
        companion_id: &CompanionId,
        message_id: &MessageId,
    ) -> Result<bool> {
        let companion = companion_id.clone();
        let message = message_id.clone();
        self.write_tx(move |tx| retract_trailing_message(tx, &companion, &message))
            .await
    }

    /// Erases conversation data and flushes the WAL, so the erased text leaves
    /// the filesystem too.
    ///
    /// With `companion_id` set, only that companion's timelines, summary, turns,
    /// inbox and conversation-class index rows go, plus the messages no other
    /// companion references any more. With `None`, all conversation data goes,
    /// including every plugin's `conversation`-class KV and index rows.
    /// `settings`-class rows, `records`, `companions` and `model_usage` are kept
    /// either way.
    pub async fn erase_conversation_history(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Result<()> {
        let companion = companion_id.cloned();
        self.write_tx(move |tx| match companion.as_ref() {
            Some(id) => erase_one_companion(tx, id),
            None => erase_all_conversations(tx),
        })
        .await?;
        // No cached vector may outlive the rows it was read from.
        self.vectors().forget(None);
        self.flush_erasure().await
    }
}

/// Inserts one message with its witnesses, answering it as stored.
pub(crate) fn append_stored_message(
    connection: &Connection,
    msg: &NewMessage,
    witnesses: &[CompanionId],
) -> Result<StoredMessage> {
    connection.execute(
        "INSERT INTO messages (id, speaker_kind, companion_id, speaker_name, turn_id,
             origin_utterance_id, origin_client_id, input, text, attachments_json,
             interrupted, internal_tool_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            msg.id.as_str(),
            enum_word("speaker kind", SPEAKERS, &msg.speaker_kind)?,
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
    let mut stored = optional_query(
        connection,
        &format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages m
             LEFT JOIN turns t ON t.id = m.turn_id WHERE m.id = ?1"
        ),
        params![msg.id.as_str()],
        message_from_row,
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
            params![
                witness.as_str(),
                msg.id.as_str(),
                stored.seq,
                msg.created_at
            ],
        )?;
    }
    stored.witness_companion_ids = witnesses.to_vec();
    Ok(stored)
}

/// The rows of one page, `limit` included, in the read direction.
fn page_rows(
    connection: &Connection,
    companion_id: Option<&CompanionId>,
    seq: i64,
    forward: bool,
    limit: i64,
) -> Result<Vec<StoredMessage>> {
    let sql = match companion_id {
        Some(_) => timeline_page(forward),
        None => master_page(forward),
    };
    let mut statement = connection.prepare(&sql)?;
    let rows = match companion_id {
        Some(id) => statement
            .query_map(params![id.as_str(), seq, limit], message_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => statement
            .query_map(params![seq, limit], message_from_row)?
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
    mut rows: Vec<StoredMessage>,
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
    for row in &mut rows {
        row.witness_companion_ids = witnesses.get(row.id.as_str()).cloned().unwrap_or_default();
    }
    Ok(HistoryPage {
        messages: rows,
        has_more,
        latest_message_id,
    })
}

/// The witnesses of the given messages, one query for the whole page.
fn load_witnesses(
    connection: &Connection,
    rows: &[StoredMessage],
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
    let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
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

/// Deletes every message one subquery names, from the search index and then
/// from the log, binding `?1` of the subquery.
pub(crate) fn delete_messages(connection: &Connection, select: &str, value: &str) -> Result<()> {
    for (table, key) in [("messages_fts", "message_id"), ("messages", "id")] {
        connection.execute(
            &format!("DELETE FROM {table} WHERE {key} IN ({select})"),
            params![value],
        )?;
    }
    Ok(())
}

/// A message belongs to `?1` when that companion authored or witnessed it, and
/// to no one else when no other companion's timeline references it.
const MINES_MESSAGES: &str = "SELECT m.id FROM messages m WHERE (
        m.companion_id = ?1
        OR EXISTS (SELECT 1 FROM companion_timeline ct
            WHERE ct.message_id = m.id AND ct.companion_id = ?1)
    ) AND NOT EXISTS (SELECT 1 FROM companion_timeline ct
        WHERE ct.message_id = m.id AND ct.companion_id <> ?1)";

/// Erases every companion's conversation data, keeping settings, records,
/// companions and usage.
fn erase_all_conversations(connection: &Connection) -> Result<()> {
    // `messages` takes every timeline row through the foreign key cascade;
    // `turns` takes its steps.
    delete_rows(
        connection,
        &[
            "messages_fts",
            "messages",
            "companion_summaries",
            "turns",
            "inbox",
        ],
        None,
    )?;
    connection.execute(
        "DELETE FROM plugin_kv WHERE data_class = ?1",
        params![DATA_CLASS_CONVERSATION],
    )?;
    plugin_index::erase_conversation_rows(connection, None)
}

/// Erases one companion's conversation data, keeping everything other
/// companions still reference.
fn erase_one_companion(connection: &Connection, companion_id: &CompanionId) -> Result<()> {
    delete_messages(connection, MINES_MESSAGES, companion_id.as_str())?;
    delete_rows(
        connection,
        &[
            "companion_timeline",
            "companion_summaries",
            "turns",
            "inbox",
        ],
        Some(companion_id.as_str()),
    )?;
    plugin_index::erase_conversation_rows(connection, Some(companion_id))
}

/// Deletes every row of `tables`, or only one companion's rows of them.
pub(crate) fn delete_rows(
    connection: &Connection,
    tables: &[&str],
    companion_id: Option<&str>,
) -> Result<()> {
    for table in tables {
        // The table names are this crate's own constants, never user data.
        match companion_id {
            Some(id) => {
                connection.execute(
                    &format!("DELETE FROM {table} WHERE companion_id = ?1"),
                    params![id],
                )?;
            }
            None => {
                connection.execute(&format!("DELETE FROM {table}"), [])?;
            }
        }
    }
    Ok(())
}

/// Rewrites the message search index from the stored text when it does not
/// cover every message, e.g. after the tokenizer changed or a migration
/// recreated the index table.
pub(crate) fn rebuild_message_index_if_needed(connection: &mut Connection) -> Result<()> {
    let messages = crate::db::row_count(connection, "messages")?;
    let indexed = crate::db::row_count(connection, "messages_fts")?;
    if messages == indexed {
        return Ok(());
    }
    tracing::info!(messages, indexed, "rebuilding the message search index");
    let stored = {
        let mut statement = connection.prepare("SELECT id, text FROM messages ORDER BY seq")?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    transaction(connection, |tx| {
        tx.execute("DELETE FROM messages_fts", [])?;
        for (id, text) in &stored {
            let tokens = tokenize_columns(text);
            tx.execute(
                "INSERT INTO messages_fts (message_id, unigrams, bigrams) VALUES (?1, ?2, ?3)",
                params![id, tokens.unigrams, tokens.bigrams],
            )?;
        }
        Ok(())
    })
}
