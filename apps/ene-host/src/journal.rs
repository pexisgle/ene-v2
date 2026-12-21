//! One companion's conversation history, stored only in the SQLite WAL.
//!
//! There is no staged file and no byte-offset index: a message, a reflection
//! summary and the memories a prompt injected are rows, so an append is one
//! `BEGIN IMMEDIATE` transaction and a restart replays what the database
//! committed rather than what a file happened to hold.

use anyhow::{Result, bail, ensure};
use ene_core::mind::{Message, Record, Role, Summary};
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::ops::Range;
use tokio_util::sync::CancellationToken;

/// How many messages one history page reads from the database.
const RECENT_PAGE: usize = 64;

pub(crate) struct Journal {
    companion: String,
    db: SqlitePool,
    shutdown: CancellationToken,
    length: usize,
    pub summary: Option<Summary>,
}

impl Journal {
    pub(crate) async fn open(
        companion: String,
        db: SqlitePool,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        let length: i64 =
            sqlx::query_scalar("SELECT count(*) FROM conversation_messages WHERE companion_id=?")
                .bind(&companion)
                .fetch_one(&db)
                .await?;
        let summary = sqlx::query_as::<_, (i64, String)>(
            "SELECT through,text FROM conversation_summaries WHERE companion_id=?
             ORDER BY through DESC LIMIT 1",
        )
        .bind(&companion)
        .fetch_optional(&db)
        .await?
        .map(|(through, text)| {
            Ok::<_, anyhow::Error>(Summary {
                through: u64::try_from(through)?,
                text,
            })
        })
        .transpose()?;
        let mut journal = Self {
            companion,
            db,
            shutdown,
            length: usize::try_from(length)?,
            summary,
        };
        journal.restore_summary().await?;
        Ok(journal)
    }

    pub(crate) async fn restore_summary(&mut self) -> Result<()> {
        let checkpoint = sqlx::query_as::<_, (i64, String)>(
            "SELECT through,summary FROM reflection_checkpoints WHERE companion_id=?",
        )
        .bind(&self.companion)
        .fetch_optional(&self.db)
        .await?;
        if let Some((through, text)) = checkpoint {
            let through = u64::try_from(through)?;
            if self
                .summary
                .as_ref()
                .is_none_or(|summary| through > summary.through)
            {
                self.append(Record::Summary(Summary { through, text }))
                    .await?;
            }
        }
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.length
    }

    pub(crate) fn unsummarized_start(&self) -> usize {
        self.summary
            .as_ref()
            .map_or(0, |summary| {
                usize::try_from(summary.through).unwrap_or(usize::MAX)
            })
            .min(self.length)
    }

    pub(crate) async fn prompt_history(
        &self,
        turn: &str,
        mut budget: usize,
    ) -> Result<Vec<Message>> {
        let start = self.unsummarized_start();
        let mut end = self.length;
        if self.last_turn_id().await?.as_deref() == Some(turn) {
            end = end.saturating_sub(1);
        }
        let mut history = Vec::new();
        while end > start {
            let first = start.max(end.saturating_sub(RECENT_PAGE));
            for message in self.messages(first..end).await?.into_iter().rev() {
                let tokens = message.prompt_tokens();
                history.push(message);
                // Retain the first message past the cap so prompt fitting still detects truncation.
                let Some(remaining) = budget.checked_sub(tokens) else {
                    history.reverse();
                    return Ok(history);
                };
                budget = remaining;
            }
            end = first;
        }
        history.reverse();
        Ok(history)
    }

    /// The messages `記憶の整理` folds into the summary, and the journal
    /// position its summary reaches.
    ///
    /// A tool call a turn made is left out: only the prompt history replays it,
    /// and the summary it lands in already covers the call.
    pub(crate) async fn reflection_messages(
        &self,
        mut budget: usize,
    ) -> Result<(Vec<Message>, usize)> {
        let start = self.unsummarized_start();
        let end = self.length.saturating_sub(4);
        let mut position = start;
        let mut messages: Vec<Message> = Vec::new();
        // The message count and the journal position where the last whole turn
        // before `position` ended, which a summary may stop at.
        let mut boundary = (0, start);
        // The journal position after the last message kept.
        let mut through = start;
        while position <= end && position < self.length {
            let page = self
                .messages(position..(position + RECENT_PAGE).min(end + 1))
                .await?;
            for message in page {
                let action = message.role == Role::Action;
                if !action
                    && messages
                        .last()
                        .is_some_and(|previous| previous.turn_id != message.turn_id)
                {
                    boundary = (messages.len(), position);
                }
                if position == end {
                    messages.truncate(boundary.0);
                    return Ok((messages, boundary.1));
                }
                if action {
                    position += 1;
                    continue;
                }
                match budget.checked_sub(message.reflection_chars()) {
                    Some(remaining) => budget = remaining,
                    None if boundary.0 == 0 => budget = 0,
                    None => {
                        messages.truncate(boundary.0);
                        return Ok((messages, boundary.1));
                    }
                }
                messages.push(message);
                position += 1;
                through = position;
            }
        }
        Ok((messages, through))
    }

    pub(crate) async fn messages(&self, range: Range<usize>) -> Result<Vec<Message>> {
        ensure!(
            range.start <= range.end && range.end <= self.length,
            "invalid conversation page"
        );
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, (String, String, String, String, i64)>(
            "SELECT id,turn_id,role,text,time FROM conversation_messages
             WHERE companion_id=? AND position>=? AND position<?
             ORDER BY position",
        )
        .bind(&self.companion)
        .bind(i64::try_from(range.start)?)
        .bind(i64::try_from(range.end)?)
        .fetch_all(&self.db)
        .await?;
        let mut messages = Vec::with_capacity(rows.len());
        for (id, turn_id, role, text, time) in rows {
            messages.push(Message {
                id,
                turn_id,
                role: parse_role(&role)?,
                text,
                time,
            });
        }
        Ok(messages)
    }

    /// The id of the message a client already sent as `client_id`.
    pub(crate) async fn sent(&self, client_id: &str) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM conversation_messages WHERE companion_id=? AND message_id=?",
        )
        .bind(&self.companion)
        .bind(client_id)
        .fetch_optional(&self.db)
        .await?)
    }

    pub(crate) async fn has_message(&self, turn: &str, role: Role) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversation_messages
             WHERE companion_id=? AND turn_id=? AND role=?)",
        )
        .bind(&self.companion)
        .bind(turn)
        .bind(role_name(role))
        .fetch_one(&self.db)
        .await?)
    }

    /// The memories the prompt injected for the given messages, by memory id.
    /// A corrected memory replaces the revision recorded for that turn.
    pub(crate) async fn injected_for(&self, messages: &[Message]) -> Result<HashMap<String, i64>> {
        let turns = messages
            .iter()
            .map(|message| message.turn_id.as_str())
            .collect::<Vec<_>>();
        let rows = sqlx::query_as::<_, (String, i64)>(
            "SELECT memory_id,revision FROM conversation_injections
             WHERE companion_id=? AND turn_id IN (SELECT value FROM json_each(?))",
        )
        .bind(&self.companion)
        .bind(serde_json::to_string(&turns)?)
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// Replaces the last message when it is the user message of `turn`, which
    /// is how a spoken input nobody answered yet takes in what the speaker went
    /// on to say. `false` when the last message is anything else.
    pub(crate) async fn rewrite_last(&self, turn: &str, message: &Message) -> Result<bool> {
        let Some(last) = self.length.checked_sub(1) else {
            return Ok(false);
        };
        let rewritten = sqlx::query(
            "UPDATE conversation_messages SET id=?,turn_id=?,text=?,time=?
             WHERE companion_id=? AND position=? AND turn_id=? AND role='user'",
        )
        .bind(&message.id)
        .bind(&message.turn_id)
        .bind(&message.text)
        .bind(message.time)
        .bind(&self.companion)
        .bind(i64::try_from(last)?)
        .bind(turn)
        .execute(&self.db)
        .await?;
        Ok(rewritten.rows_affected() == 1)
    }

    /// Takes back the last entry when it is the user message of `turn`, which is
    /// how a turn that failed before anything answered frees its words to be
    /// sent again. The words come back, or `None` when anything else is last: a
    /// reply, a tool call, a newer message, or a message the summary already
    /// covers.
    pub(crate) async fn retract(&mut self, turn: &str) -> Result<Option<String>> {
        ensure!(
            !self.shutdown.is_cancelled(),
            "conversation journal is shutting down"
        );
        let Some(position) = self.length.checked_sub(1) else {
            return Ok(None);
        };
        if position < self.unsummarized_start() {
            return Ok(None);
        }
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let text = sqlx::query_scalar(
            "DELETE FROM conversation_messages
             WHERE companion_id=? AND position=? AND turn_id=? AND role='user'
             RETURNING text",
        )
        .bind(&self.companion)
        .bind(i64::try_from(position)?)
        .bind(turn)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(text) = text else {
            return Ok(None);
        };
        tx.commit().await?;
        // Positions stay contiguous and the boundary unmoved: the entry taken was
        // the last one, past every summarized message.
        self.length = position;
        Ok(Some(text))
    }

    pub(crate) async fn append(&mut self, record: Record) -> Result<()> {
        ensure!(
            !self.shutdown.is_cancelled(),
            "conversation journal is shutting down"
        );
        let position = i64::try_from(self.length)?;
        let mut next_length = self.length;
        let mut next_summary = self.summary.clone();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        match &record {
            Record::Entry { message, client_id } => {
                insert_message(
                    &mut tx,
                    &self.companion,
                    position,
                    message,
                    client_id.as_deref(),
                )
                .await?;
                next_length += 1;
            }
            Record::Summary(summary) => {
                let through = i64::try_from(summary.through)?;
                ensure!(through <= position, "invalid summary boundary");
                ensure!(
                    self.summary
                        .as_ref()
                        .is_none_or(|saved| summary.through > saved.through),
                    "nonmonotonic summary"
                );
                sqlx::query(
                    "INSERT INTO conversation_summaries(companion_id,through,text) VALUES(?,?,?)
                     ON CONFLICT(companion_id,through) DO UPDATE SET text=excluded.text",
                )
                .bind(&self.companion)
                .bind(through)
                .bind(&summary.text)
                .execute(&mut *tx)
                .await?;
                next_summary = Some(summary.clone());
            }
            Record::Injection { turn_id, memories } => {
                for (memory_id, revision) in memories {
                    sqlx::query(
                        "INSERT INTO conversation_injections(companion_id,turn_id,memory_id,revision)
                         VALUES(?,?,?,?)
                         ON CONFLICT(companion_id,turn_id,memory_id)
                         DO UPDATE SET revision=excluded.revision",
                    )
                    .bind(&self.companion)
                    .bind(turn_id)
                    .bind(memory_id)
                    .bind(revision)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        self.length = next_length;
        self.summary = next_summary;
        Ok(())
    }

    async fn last_turn_id(&self) -> Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT turn_id FROM conversation_messages WHERE companion_id=?
             ORDER BY position DESC LIMIT 1",
        )
        .bind(&self.companion)
        .fetch_optional(&self.db)
        .await?)
    }
}

async fn insert_message(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    companion: &str,
    position: i64,
    message: &Message,
    client_id: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO conversation_messages
         (companion_id,position,id,turn_id,role,text,time,message_id)
         VALUES(?,?,?,?,?,?,?,?)",
    )
    .bind(companion)
    .bind(position)
    .bind(&message.id)
    .bind(&message.turn_id)
    .bind(role_name(message.role))
    .bind(&message.text)
    .bind(message.time)
    .bind(client_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

const fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Trigger => "trigger",
        Role::Action => "action",
    }
}

fn parse_role(name: &str) -> Result<Role> {
    match name {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        "trigger" => Ok(Role::Trigger),
        "action" => Ok(Role::Action),
        other => bail!("invalid conversation role {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(position: usize) -> Message {
        Message {
            id: format!("message-{position}"),
            turn_id: format!("turn-{position}"),
            role: Role::User,
            text: format!("entry {position}"),
            time: 0,
        }
    }

    fn entry(position: usize, client_id: Option<&str>) -> Record {
        Record::Entry {
            message: message(position),
            client_id: client_id.map(str::to_owned),
        }
    }

    async fn journal(root: &std::path::Path) -> Result<Journal> {
        let db = crate::store::open(root).await?;
        Journal::open("ene".into(), db, CancellationToken::new()).await
    }

    #[tokio::test]
    async fn history_paginates_across_page_boundaries_after_a_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let count = 3 * RECENT_PAGE;
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open("ene".into(), db.clone(), CancellationToken::new()).await?;
        for position in 0..count {
            journal.append(entry(position, None)).await?;
        }
        assert_eq!(journal.len(), count);
        // A page keeps its order.
        let page = journal.messages(count - 10..count).await?;
        let expected: Vec<String> = (count - 10..count)
            .map(|position| format!("entry {position}"))
            .collect();
        assert_eq!(
            page.iter()
                .map(|message| message.text.clone())
                .collect::<Vec<_>>(),
            expected
        );
        drop(journal);

        let journal = Journal::open("ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.len(), count);
        let history = journal
            .prompt_history("turn-unknown", 3 * ("entry 0".len() + 16))
            .await?;
        assert!(history.len() < count, "the budget trims the history");
        assert_eq!(
            history.last().map(|message| message.text.as_str()),
            Some("entry 191")
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_current_turn_is_left_out_of_its_own_prompt_history() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut journal = journal(root.path()).await?;
        journal.append(entry(0, None)).await?;
        let history = journal.prompt_history("turn-0", 10_000).await?;
        assert!(history.is_empty(), "a turn never re-reads its own message");
        let history = journal.prompt_history("other", 10_000).await?;
        assert_eq!(history.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_restart_replays_every_committed_message_and_client_id() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open("ene".into(), db.clone(), CancellationToken::new()).await?;
        journal.append(entry(0, Some("client-message"))).await?;
        for position in 1..5 {
            journal.append(entry(position, None)).await?;
        }
        drop(journal);

        // The rows are the durable tail: a second connection already sees them.
        let direct: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_messages")
            .fetch_one(&db)
            .await?;
        assert_eq!(direct, 5);

        let mut journal = Journal::open("ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.len(), 5);
        assert_eq!(
            journal.sent("client-message").await?.as_deref(),
            Some("message-0")
        );
        assert_eq!(journal.sent("never-sent").await?, None);
        journal.append(entry(5, None)).await?;
        assert_eq!(journal.len(), 6);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_turns_message_is_taken_back_with_its_client_id() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut journal = journal(root.path()).await?;
        journal.append(entry(0, None)).await?;
        journal.append(entry(1, None)).await?;
        journal
            .append(Record::Summary(Summary {
                through: 2,
                text: "the summarized start".into(),
            }))
            .await?;
        journal.append(entry(2, Some("client-2"))).await?;

        assert_eq!(journal.retract("turn-2").await?.as_deref(), Some("entry 2"));
        assert_eq!(journal.len(), 2);
        assert_eq!(journal.unsummarized_start(), 2);
        assert_eq!(journal.sent("client-2").await?, None);
        // The summarized start is not a turn's to take back.
        assert_eq!(journal.retract("turn-1").await?, None);
        assert_eq!(journal.len(), 2);

        // The position the message left is free again, the same client id too.
        journal.append(entry(2, Some("client-2"))).await?;
        assert_eq!(journal.len(), 3);
        assert_eq!(
            journal.sent("client-2").await?.as_deref(),
            Some("message-2")
        );
        Ok(())
    }

    /// Anything a turn put after its message keeps that message: the host only
    /// takes back what nothing of the turn answered.
    #[tokio::test]
    async fn a_message_a_reply_or_a_call_follows_stays() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut journal = journal(root.path()).await?;
        journal.append(entry(0, None)).await?;
        journal
            .append(Record::Entry {
                message: Message {
                    id: "call".into(),
                    turn_id: "turn-0".into(),
                    role: Role::Action,
                    text: r#"{"call":"call-1","tool":"work","arguments":{},"output":"started"}"#
                        .into(),
                    time: 0,
                },
                client_id: None,
            })
            .await?;
        assert_eq!(journal.retract("turn-0").await?, None);
        assert_eq!(journal.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn repeated_summary_failures_keep_the_history_consistent_after_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open("ene".into(), db.clone(), CancellationToken::new()).await?;
        let count = 3 * RECENT_PAGE;
        for position in 0..count {
            journal.append(entry(position, None)).await?;
            if (position + 1) % RECENT_PAGE == 0 {
                let failed = journal
                    .append(Record::Summary(Summary {
                        through: (position + 2) as u64,
                        text: "summary with an invalid boundary".into(),
                    }))
                    .await;
                assert!(failed.is_err());
                assert_eq!(journal.len(), position + 1);
            }
        }
        assert!(journal.summary.is_none());
        drop(journal);

        let journal = Journal::open("ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.len(), count);
        assert_eq!(journal.unsummarized_start(), 0);
        let (reflection, through) = journal
            .reflection_messages(2 * ("entry 0".len() + 128))
            .await?;
        assert_eq!(through, 2);
        assert_eq!(
            reflection
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["entry 0", "entry 1"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_oversized_first_turn_is_split_without_losing_text_or_advancing_the_journal()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut journal = journal(root.path()).await?;
        let text = "あいうえお".repeat(200);
        journal
            .append(Record::Entry {
                message: Message {
                    text: text.clone(),
                    ..message(0)
                },
                client_id: None,
            })
            .await?;
        for index in 1..6 {
            journal.append(entry(index, None)).await?;
        }
        let budget = 400;
        let (messages, _through) = journal.reflection_messages(budget).await?;
        assert_eq!(messages.len(), 1);
        let batches = ene_core::mind::reflection_batches(messages, budget);
        assert!(batches.len() > 1);
        let excerpts: Vec<_> = batches.into_iter().flatten().collect();
        assert!(
            excerpts
                .iter()
                .all(|message| message.reflection_chars() <= budget)
        );
        assert_eq!(
            excerpts
                .into_iter()
                .map(|message| message.text)
                .collect::<String>(),
            text
        );
        assert_eq!(journal.unsummarized_start(), 0);
        Ok(())
    }

    /// A tool call is the prompt history's own record: the summary it lands in
    /// already covers it, and reflection reads only what was said.
    #[tokio::test]
    async fn reflection_reads_no_action_and_its_summary_covers_the_call() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut journal = journal(root.path()).await?;
        let call = Message {
            id: "call".into(),
            turn_id: "turn-0".into(),
            role: Role::Action,
            text: r#"{"call":"call-1","tool":"work","arguments":{},"output":"started"}"#.into(),
            time: 0,
        };
        journal
            .append(Record::Entry {
                message: call,
                client_id: None,
            })
            .await?;
        for position in 1..9 {
            journal.append(entry(position, None)).await?;
        }
        let (reflection, through) = journal.reflection_messages(100_000).await?;
        assert!(
            reflection
                .iter()
                .all(|message| message.role != Role::Action),
            "reflection reads no call"
        );
        assert_eq!(
            reflection
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["entry 1", "entry 2", "entry 3", "entry 4"]
        );
        // The summary reaches past the call, so it is never read again.
        assert_eq!(through, 5);
        Ok(())
    }

    #[tokio::test]
    async fn a_summary_is_stored_once_and_survives_a_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open("ene".into(), db.clone(), CancellationToken::new()).await?;
        for position in 0..5 {
            journal.append(entry(position, None)).await?;
        }
        journal
            .append(Record::Summary(Summary {
                through: 2,
                text: "earlier summary".into(),
            }))
            .await?;
        assert_eq!(journal.unsummarized_start(), 2);
        drop(journal);

        let journal = Journal::open("ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.len(), 5);
        assert_eq!(journal.unsummarized_start(), 2);
        let summary = journal
            .summary
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("summary"))?;
        assert_eq!(summary.through, 2);
        assert_eq!(summary.text, "earlier summary");
        Ok(())
    }

    #[tokio::test]
    async fn an_interrupted_reflection_checkpoint_becomes_the_summary() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open("ene".into(), db.clone(), CancellationToken::new()).await?;
        for position in 0..10 {
            journal.append(entry(position, None)).await?;
        }
        drop(journal);
        sqlx::query("INSERT INTO reflection_checkpoints VALUES('ene',7,'interrupted summary')")
            .execute(&db)
            .await?;
        let journal = Journal::open("ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.unsummarized_start(), 7);
        let summary = journal
            .summary
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("summary"))?;
        assert_eq!(summary.text, "interrupted summary");
        Ok(())
    }

    #[tokio::test]
    async fn injections_are_read_back_per_turn_and_follow_a_correction() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut journal = journal(root.path()).await?;
        journal.append(entry(0, None)).await?;
        journal.append(entry(1, None)).await?;
        journal
            .append(Record::Injection {
                turn_id: "turn-0".into(),
                memories: vec![("memory-a".into(), 1)],
            })
            .await?;
        let first = journal.messages(0..2).await?;
        assert_eq!(
            journal.injected_for(&first).await?,
            HashMap::from([("memory-a".to_owned(), 1)])
        );
        journal
            .append(Record::Injection {
                turn_id: "turn-0".into(),
                memories: vec![("memory-a".into(), 2)],
            })
            .await?;
        assert_eq!(
            journal.injected_for(&first).await?,
            HashMap::from([("memory-a".to_owned(), 2)]),
            "a corrected memory replaces the recorded revision"
        );
        let second = journal.messages(1..2).await?;
        assert!(journal.injected_for(&second).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_message_proves_a_turn_did_not_reply() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut journal = journal(root.path()).await?;
        journal.append(entry(0, None)).await?;
        assert!(journal.has_message("turn-0", Role::User).await?);
        assert!(!journal.has_message("turn-0", Role::Assistant).await?);
        Ok(())
    }

    #[tokio::test]
    async fn a_shutting_down_journal_refuses_a_write() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shutdown = CancellationToken::new();
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open("ene".into(), db, shutdown.clone()).await?;
        shutdown.cancel();
        assert!(journal.append(entry(0, None)).await.is_err());
        assert_eq!(journal.len(), 0);
        Ok(())
    }
}
