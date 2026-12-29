//! The master message log, each companion's continuous timeline over it, the
//! sliding summaries, full-text search, trailing-message retraction, and
//! conversation erasure.
//!
//! A message leaves a companion's timeline only by retraction (a failed
//! turn's trailing message) or by erasure; there is no forgetting flag on
//! the message itself.

use crate::db::{CoreStore, Result, StoreError, escape_like, other, placeholders_from, safe_sql};
use crate::plugin_kv::DATA_CLASS_CONVERSATION;
use ene_domain::id::{ClientId, CompanionId, MessageId, TurnId, UtteranceId};
use ene_domain::types::SpeakerKind;
use sqlx::{Sqlite, SqlitePool, Transaction};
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

#[derive(sqlx::FromRow)]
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
}

impl MessageRow {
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
            witness_companion_ids: witnesses,
        })
    }
}

#[derive(sqlx::FromRow)]
struct SearchRow {
    seq: i64,
    id: String,
    speaker_name: String,
    text: String,
    created_at: String,
}

impl SearchRow {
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

#[derive(sqlx::FromRow)]
struct SummaryRow {
    companion_id: String,
    up_to_message_id: String,
    up_to_message_seq: i64,
    summary_text: String,
    updated_at: String,
}

impl SummaryRow {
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
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query_as::<_, MessageRow>(
            "INSERT INTO messages (id, speaker_kind, companion_id, speaker_name, turn_id,
                 origin_utterance_id, origin_client_id, input, text, attachments_json,
                 interrupted, internal_tool_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             RETURNING *",
        )
        .bind(msg.id.as_str())
        .bind(speaker_kind_to_db(msg.speaker_kind))
        .bind(msg.companion_id.as_ref().map(CompanionId::as_str))
        .bind(&msg.speaker_name)
        .bind(msg.turn_id.as_ref().map(TurnId::as_str))
        .bind(msg.origin_utterance_id.as_ref().map(UtteranceId::as_str))
        .bind(msg.origin_client_id.as_ref().map(ClientId::as_str))
        .bind(&msg.input)
        .bind(&msg.text)
        .bind(&msg.attachments_json)
        .bind(msg.interrupted)
        .bind(&msg.internal_tool_json)
        .bind(&msg.created_at)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO messages_fts (message_id, text) VALUES (?1, ?2)")
            .bind(msg.id.as_str())
            .bind(&msg.text)
            .execute(&mut *tx)
            .await?;
        for witness in witnesses {
            sqlx::query(
                "INSERT INTO companion_timeline (companion_id, message_id, message_seq, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(witness.as_str())
            .bind(msg.id.as_str())
            .bind(row.seq)
            .bind(&msg.created_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        row.into_stored(witnesses.to_vec())
    }

    /// Whether the person's words for one utterance are stored, so a resend of
    /// the same sentence is accepted without running again.
    pub async fn has_user_utterance(&self, utterance_id: &UtteranceId) -> Result<bool> {
        let found = sqlx::query_scalar::<_, i64>(
            "SELECT seq FROM messages WHERE origin_utterance_id = ?1 AND speaker_kind = 'user'
             LIMIT 1",
        )
        .bind(utterance_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    /// The stored sequence position of one message id, when it exists.
    pub async fn message_seq(&self, message_id: &MessageId) -> Result<Option<i64>> {
        let seq = sqlx::query_scalar::<_, i64>("SELECT seq FROM messages WHERE id = ?1")
            .bind(message_id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        Ok(seq)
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
        let rows = self
            .page_rows(companion_id, seq, forward, limit + 1)
            .await?;
        let latest_message_id = self.latest_message_id(companion_id).await?;
        finish_page(&self.pool, rows, limit, forward, latest_message_id).await
    }

    /// The rows of one page, `limit` included, in the read direction.
    async fn page_rows(
        &self,
        companion_id: Option<&CompanionId>,
        seq: i64,
        forward: bool,
        limit: i64,
    ) -> Result<Vec<MessageRow>> {
        const TIMELINE_FORWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id, \
             m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, \
             m.text, m.attachments_json, m.interrupted, \
             m.internal_tool_json, m.created_at
             FROM companion_timeline ct JOIN messages m ON m.id = ct.message_id
             WHERE ct.companion_id = ?1 AND m.seq > ?2 ORDER BY m.seq ASC LIMIT ?3";
        const TIMELINE_BACKWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id, \
             m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, \
             m.text, m.attachments_json, m.interrupted, \
             m.internal_tool_json, m.created_at
             FROM companion_timeline ct JOIN messages m ON m.id = ct.message_id
             WHERE ct.companion_id = ?1 AND m.seq < ?2 ORDER BY m.seq DESC LIMIT ?3";
        const MASTER_FORWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id, \
             m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, \
             m.text, m.attachments_json, m.interrupted, \
             m.internal_tool_json, m.created_at
             FROM messages m WHERE m.seq > ?1 ORDER BY m.seq ASC LIMIT ?2";
        const MASTER_BACKWARD: &str = "SELECT m.seq, m.id, m.speaker_kind, m.companion_id, \
             m.speaker_name, m.turn_id, m.origin_utterance_id, m.origin_client_id, m.input, \
             m.text, m.attachments_json, m.interrupted, \
             m.internal_tool_json, m.created_at
             FROM messages m WHERE m.seq < ?1 ORDER BY m.seq DESC LIMIT ?2";
        let rows = match (companion_id, forward) {
            (Some(id), true) => {
                sqlx::query_as::<_, MessageRow>(TIMELINE_FORWARD)
                    .bind(id.as_str())
                    .bind(seq)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
            (Some(id), false) => {
                sqlx::query_as::<_, MessageRow>(TIMELINE_BACKWARD)
                    .bind(id.as_str())
                    .bind(seq)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, true) => {
                sqlx::query_as::<_, MessageRow>(MASTER_FORWARD)
                    .bind(seq)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, false) => {
                sqlx::query_as::<_, MessageRow>(MASTER_BACKWARD)
                    .bind(seq)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows)
    }

    /// The newest message id of the filtered log, when it has any message.
    async fn latest_message_id(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Result<Option<MessageId>> {
        let id = match companion_id {
            Some(id) => sqlx::query_scalar::<_, String>(
                "SELECT m.id FROM companion_timeline ct JOIN messages m ON m.id = ct.message_id \
                     WHERE ct.companion_id = ?1 ORDER BY m.seq DESC LIMIT 1",
            )
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?,
            None => {
                sqlx::query_scalar::<_, String>("SELECT id FROM messages ORDER BY seq DESC LIMIT 1")
                    .fetch_optional(&self.pool)
                    .await?
            }
        };
        Ok(id.map(MessageId::from))
    }

    /// Full-text search over one companion's timeline, newest first.
    ///
    /// Only rows still present in `companion_timeline` join. The trigram
    /// index needs at least three characters, so shorter queries fall back
    /// to a `LIKE` substring match.
    pub async fn search_companion_history(
        &self,
        companion_id: &CompanionId,
        query: &str,
        limit: u32,
    ) -> Result<Vec<HistorySearchHit>> {
        let limit = i64::from(limit.clamp(1, 100));
        if query.chars().count() >= 3 {
            self.search_fts(companion_id, query, limit).await
        } else {
            self.search_like(companion_id, query, limit).await
        }
    }

    /// The trigram index path: a quoted phrase is a substring match.
    async fn search_fts(
        &self,
        companion_id: &CompanionId,
        query: &str,
        limit: i64,
    ) -> Result<Vec<HistorySearchHit>> {
        let phrase = format!("\"{}\"", query.replace('"', "\"\""));
        let rows = sqlx::query_as::<_, SearchRow>(
            "SELECT m.seq, m.id, m.speaker_name, m.text, m.created_at
             FROM messages_fts
             JOIN messages m ON m.id = messages_fts.message_id
             JOIN companion_timeline ct ON ct.message_id = m.id AND ct.companion_id = ?1
             WHERE messages_fts MATCH ?2
             ORDER BY m.seq DESC LIMIT ?3",
        )
        .bind(companion_id.as_str())
        .bind(&phrase)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(SearchRow::into_hit).collect())
    }

    /// The `LIKE` fallback for queries too short for the trigram index.
    async fn search_like(
        &self,
        companion_id: &CompanionId,
        query: &str,
        limit: i64,
    ) -> Result<Vec<HistorySearchHit>> {
        let pattern = format!("%{}%", escape_like(query));
        let rows = sqlx::query_as::<_, SearchRow>(
            "SELECT m.seq, m.id, m.speaker_name, m.text, m.created_at
             FROM messages m
             JOIN companion_timeline ct ON ct.message_id = m.id AND ct.companion_id = ?1
             WHERE m.text LIKE ?2 ESCAPE '\\'
             ORDER BY m.seq DESC LIMIT ?3",
        )
        .bind(companion_id.as_str())
        .bind(&pattern)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(SearchRow::into_hit).collect())
    }

    /// The summary one companion's history is currently folded into.
    pub async fn get_summary(&self, companion_id: &CompanionId) -> Result<Option<SummaryRecord>> {
        let row = sqlx::query_as::<_, SummaryRow>(
            "SELECT companion_id, up_to_message_id, up_to_message_seq,
                 summary_text, updated_at FROM companion_summaries WHERE companion_id = ?1",
        )
        .bind(companion_id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(SummaryRow::into_record))
    }

    /// Saves the summary one companion's history is folded into, replacing
    /// any earlier one. Fails with [`StoreError::NotFound`] when the
    /// companion no longer exists: `erase_conversation_history` and
    /// `delete_companion` cancel a computed summary by removing the
    /// companion's data, so no generation check is needed here.
    pub async fn save_summary(&self, update: &SummaryUpdate) -> Result<()> {
        let saved = sqlx::query(
            "INSERT INTO companion_summaries
                 (companion_id, up_to_message_id, up_to_message_seq, summary_text, updated_at)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE EXISTS (SELECT 1 FROM companions WHERE id = ?1)
             ON CONFLICT (companion_id) DO UPDATE SET
               up_to_message_id = excluded.up_to_message_id,
               up_to_message_seq = excluded.up_to_message_seq,
               summary_text = excluded.summary_text,
               updated_at = excluded.updated_at",
        )
        .bind(update.companion_id.as_str())
        .bind(update.up_to_message_id.as_str())
        .bind(update.up_to_message_seq)
        .bind(&update.summary_text)
        .bind(&update.updated_at)
        .execute(&self.pool)
        .await?;
        if saved.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!(
                "companion {}",
                update.companion_id.as_str()
            )));
        }
        Ok(())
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
        let mut tx = self.pool.begin().await?;
        let id = companion_id.as_str();
        let mid = message_id.as_str();
        let trailing = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS (
                 SELECT 1 FROM companion_timeline ct
                 WHERE ct.companion_id = ?1 AND ct.message_id = ?2
                   AND NOT EXISTS (SELECT 1 FROM companion_timeline newer
                       WHERE newer.companion_id = ?1 AND newer.message_seq > ct.message_seq))",
        )
        .bind(id)
        .bind(mid)
        .fetch_one(&mut *tx)
        .await?;
        if trailing == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query("DELETE FROM companion_timeline WHERE companion_id = ?1 AND message_id = ?2")
            .bind(id)
            .bind(mid)
            .execute(&mut *tx)
            .await?;
        let shared = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS (SELECT 1 FROM companion_timeline WHERE message_id = ?1)",
        )
        .bind(mid)
        .fetch_one(&mut *tx)
        .await?;
        if shared == 0 {
            sqlx::query("DELETE FROM messages_fts WHERE message_id = ?1")
                .bind(mid)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM messages WHERE id = ?1")
                .bind(mid)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Erases conversation data and flushes the WAL, so the erased text
    /// leaves the filesystem too.
    ///
    /// With `companion_id` set, only that companion's timelines, summary,
    /// turns (with their steps), work sessions, interactions and inbox go,
    /// plus the messages no other companion references any more. With `None`,
    /// all conversation data goes, including every plugin's
    /// `conversation`-class KV rows. `settings`-class KV rows, `records`,
    /// `companions` and `model_usage` are kept either way. Plugin KV has no
    /// companion column, so a single-companion erasure leaves plugin KV to
    /// the plugins' own erasure hooks.
    pub async fn erase_conversation_history(
        &self,
        companion_id: Option<&CompanionId>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        match companion_id {
            Some(id) => erase_one_companion(&mut tx, id).await?,
            None => erase_all_conversations(&mut tx).await?,
        }
        tx.commit().await?;
        self.flush_erasure().await
    }
}

/// Turns raw page rows into a page: applies the limit, restores oldest-first
/// order, and loads each message's witnesses.
async fn finish_page(
    pool: &SqlitePool,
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
    let witnesses = load_witnesses(pool, &rows).await?;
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
async fn load_witnesses(
    pool: &SqlitePool,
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
    let mut query = sqlx::query_as::<_, (String, String)>(safe_sql(&sql));
    for row in rows {
        query = query.bind(&row.id);
    }
    for (message_id, companion_id) in query.fetch_all(pool).await? {
        witnesses
            .entry(message_id)
            .or_default()
            .push(CompanionId::from(companion_id));
    }
    Ok(witnesses)
}

/// Erases every companion's conversation data, keeping settings, records,
/// companions and usage.
async fn erase_all_conversations(tx: &mut Transaction<'_, Sqlite>) -> Result<()> {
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
        sqlx::query(safe_sql(&format!("DELETE FROM {table}")))
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("DELETE FROM plugin_kv WHERE data_class = ?1")
        .bind(DATA_CLASS_CONVERSATION)
        .execute(&mut **tx)
        .await?;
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
async fn erase_one_companion(
    tx: &mut Transaction<'_, Sqlite>,
    companion_id: &CompanionId,
) -> Result<()> {
    let id = companion_id.as_str();
    sqlx::query(safe_sql(&format!(
        "DELETE FROM messages_fts WHERE message_id IN ({MINES_MESSAGES})"
    )))
    .bind(id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(safe_sql(&format!(
        "DELETE FROM messages WHERE id IN ({MINES_MESSAGES})"
    )))
    .bind(id)
    .execute(&mut **tx)
    .await?;
    for table in [
        "companion_timeline",
        "companion_summaries",
        "turns",
        "work_sessions",
        "interactions",
        "inbox",
    ] {
        // The table names are this crate's own constants, never user data.
        sqlx::query(safe_sql(&format!(
            "DELETE FROM {table} WHERE companion_id = ?1"
        )))
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companions::NewCompanion;
    use crate::plugin_kv::{DATA_CLASS_CONVERSATION, DATA_CLASS_SETTINGS};
    use crate::turns::{NewTurn, NewTurnStep, TurnStepKind};
    use crate::usage::UsageIncrement;
    use crate::work::{
        INTERACTION_STATUS_PENDING, InteractionRecord, NewInboxItem, RUN_STATUS_RUNNING,
        RunOutcome, WorkRunRecord, WorkSessionRecord,
    };
    use ene_domain::id::{ConnectionId, InteractionId, PluginId, TurnId, WorkRunId, WorkSessionId};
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

    /// A turn of `companion` with one input step and one response step whose
    /// parts hold reasoning text.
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
                state: "thinking".to_owned(),
                started_at: NOW.to_owned(),
            })
            .await?;
        store
            .append_turn_step(&NewTurnStep {
                turn_id: TurnId::from(id),
                position: 0,
                kind: TurnStepKind::Input,
                parts_json: "[]".to_owned(),
                connection_id: None,
                model: None,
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
    async fn search_finds_text_only_within_a_companions_timeline() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        make_companion(&store, "ene").await?;
        make_companion(&store, "mio").await?;
        let hidden = say(&store, "the secret plan is hidden", &["ene"]).await?;
        say(&store, "an ordinary message", &["ene", "mio"]).await?;
        say(&store, "こんにちは世界", &["ene"]).await?;

        // Trigram search matches substrings of three characters and more.
        let hits = store
            .search_companion_history(&CompanionId::from("ene"), "secret plan", 10)
            .await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, hidden.id);
        let hits = store
            .search_companion_history(&CompanionId::from("ene"), "んにち", 10)
            .await?;
        assert_eq!(hits.len(), 1);
        // Shorter queries fall back to LIKE.
        let hits = store
            .search_companion_history(&CompanionId::from("ene"), "se", 10)
            .await?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, hidden.id);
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
    /// exclusive message, a turn with reasoning steps each, plugin KV of both
    /// classes, a record, usage, and one of every work row.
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
        erasure_fixture(&store).await?;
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
        // Conversation-class KV goes; settings, records, companions and
        // usage are kept.
        assert!(store.kv_get(&plugin, "mind").await?.is_none());
        assert!(store.kv_get(&plugin, "volume").await?.is_some());
        assert!(store.get_record::<String>("policy", "one").await?.is_some());
        assert_eq!(store.list_companions().await?.len(), 2);
        assert_eq!(store.query_usage(None, None).await?.len(), 1);
        Ok(())
    }
}
