mod index;

use self::index::{Index, role_name};
use crate::error::conflict;
use anyhow::{Context, Result, ensure};
use ene_core::mind::{Message, Record, Role, Summary};
use sqlx::SqlitePool;
use std::{borrow::Cow, collections::HashMap, io::SeekFrom, ops::Range, path::PathBuf};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncBufReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _, BufReader},
};
use tokio_util::sync::CancellationToken;

const RECENT_PAGE: usize = 64;

pub(crate) struct Journal {
    path: PathBuf,
    companion: String,
    db: SqlitePool,
    shutdown: CancellationToken,
    index: Index,
    entries: Vec<Message>,
    pub summary: Option<Summary>,
}

impl Journal {
    pub(crate) async fn open(
        path: PathBuf,
        companion: String,
        db: SqlitePool,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        let index = Index::load(&db, &companion).await?;
        let mut journal = Self {
            path,
            companion,
            db,
            shutdown,
            index,
            entries: Vec::new(),
            summary: None,
        };
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(&journal.path)
            .await
        {
            Ok(file) => file,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && journal.index.bytes == 0 =>
            {
                journal.restore_summary().await?;
                return Ok(journal);
            }
            Err(error) => return Err(error.into()),
        };
        let actual = i64::try_from(file.metadata().await?.len())?;
        ensure!(
            actual >= journal.index.bytes,
            "conversation file is shorter than its index"
        );
        let mut reader = BufReader::new(file);
        if actual > journal.index.bytes {
            journal
                .index
                .recover_tail(&journal.db, &journal.companion, &mut reader)
                .await?;
        }
        if let Some(offset) = journal.index.summary_offset {
            reader.seek(SeekFrom::Start(offset as u64)).await?;
            let Record::Summary(summary) = read_record(&mut reader, &mut Vec::new()).await? else {
                anyhow::bail!("conversation summary index points to a different record");
            };
            ensure!(
                summary.through == journal.index.summary_through as u64,
                "conversation summary index disagrees with the file"
            );
            journal.summary = Some(summary);
        }
        drop(reader);
        journal.restore_summary().await?;
        journal.entries = journal
            .read_disk(journal.len().saturating_sub(RECENT_PAGE)..journal.len())
            .await?;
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
        self.index.message_count as usize
    }

    pub(crate) fn unsummarized_start(&self) -> usize {
        self.index.summary_through as usize
    }

    pub(crate) async fn prompt_history(
        &self,
        turn: &str,
        mut budget: usize,
    ) -> Result<Vec<Message>> {
        let start = self.unsummarized_start();
        let mut end = self.len();
        if self.entries.last().is_some_and(|last| last.turn_id == turn) {
            end = end.saturating_sub(1);
        }
        let mut history = Vec::new();
        let resident = self.resident_start();
        while end > start {
            let first = if end > resident {
                start.max(resident)
            } else {
                start.max(end.saturating_sub(RECENT_PAGE))
            };
            for message in self.messages(first..end).await?.iter().rev() {
                history.push(message.clone());
                // Retain the first message past the cap so prompt fitting still detects truncation.
                let Some(remaining) = budget.checked_sub(message.prompt_tokens()) else {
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

    pub(crate) async fn reflection_messages(&self, mut budget: usize) -> Result<Vec<Message>> {
        let end = self.len().saturating_sub(4);
        let mut position = self.unsummarized_start();
        let mut messages: Vec<Message> = Vec::new();
        let mut boundary = 0;
        while position <= end && position < self.len() {
            let page = self
                .messages(position..(position + RECENT_PAGE).min(end + 1))
                .await?;
            for message in page.iter() {
                if messages
                    .last()
                    .is_some_and(|previous| previous.turn_id != message.turn_id)
                {
                    boundary = messages.len();
                }
                if position == end {
                    messages.truncate(boundary);
                    return Ok(messages);
                }
                match budget.checked_sub(message.reflection_chars()) {
                    Some(remaining) => budget = remaining,
                    None if boundary == 0 => budget = 0,
                    None => {
                        messages.truncate(boundary);
                        return Ok(messages);
                    }
                }
                messages.push(message.clone());
                position += 1;
            }
        }
        Ok(messages)
    }

    fn resident_start(&self) -> usize {
        self.len() - self.entries.len()
    }

    pub(crate) async fn messages(&self, range: Range<usize>) -> Result<Cow<'_, [Message]>> {
        ensure!(
            range.start <= range.end && range.end <= self.len(),
            "invalid conversation page"
        );
        let resident = self.resident_start();
        if range.start >= resident {
            return Ok(Cow::Borrowed(
                &self.entries[range.start - resident..range.end - resident],
            ));
        }
        Ok(Cow::Owned(self.read_disk(range).await?))
    }

    async fn read_disk(&self, range: Range<usize>) -> Result<Vec<Message>> {
        let mut entries = Vec::with_capacity(range.len());
        if range.is_empty() {
            return Ok(entries);
        }
        let offset: i64 = sqlx::query_scalar(
            "SELECT byte_offset FROM journal_records WHERE companion_id=? AND position=?",
        )
        .bind(&self.companion)
        .bind(i64::try_from(range.start)?)
        .fetch_one(&self.db)
        .await?;
        let mut reader = BufReader::new(File::open(&self.path).await?);
        reader.seek(SeekFrom::Start(offset as u64)).await?;
        let mut line = Vec::new();
        while entries.len() < range.len() {
            if let Record::Entry { message, .. } = read_record(&mut reader, &mut line).await? {
                entries.push(message);
            }
        }
        Ok(entries)
    }

    pub(crate) async fn receipt(&self, key: &str, fingerprint: &str) -> Result<Option<String>> {
        let row = sqlx::query_as::<_, (String, String)>(
            "SELECT fingerprint,message_id FROM journal_records WHERE request_key=?",
        )
        .bind(key)
        .fetch_optional(&self.db)
        .await?;
        match row {
            Some((saved, _)) if saved != fingerprint => Err(conflict("request key already used")),
            Some((_, id)) => Ok(Some(id)),
            None => Ok(None),
        }
    }

    pub(crate) async fn has_message(&self, turn: &str, role: Role) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM journal_records WHERE companion_id=? AND turn_id=? AND role=?)",
        ).bind(&self.companion).bind(turn).bind(role_name(role)).fetch_one(&self.db).await?)
    }

    pub(crate) async fn injected_for(&self, messages: &[Message]) -> Result<HashMap<String, i64>> {
        let turns = messages
            .iter()
            .map(|message| &message.turn_id)
            .collect::<Vec<_>>();
        let offsets = sqlx::query_scalar::<_, i64>(
            "SELECT max(r.byte_offset) FROM journal_records r JOIN json_each(?) turns ON r.turn_id=turns.value
             WHERE r.companion_id=? AND r.role='injection'
             GROUP BY r.turn_id ORDER BY max(turns.key)",
        )
        .bind(serde_json::to_string(&turns)?)
        .bind(&self.companion)
        .fetch_all(&self.db)
        .await?;
        let mut injected = HashMap::new();
        if !offsets.is_empty() {
            let mut reader = BufReader::new(File::open(&self.path).await?);
            let mut line = Vec::new();
            for offset in offsets {
                reader.seek(SeekFrom::Start(offset as u64)).await?;
                let Record::Injection { memories, .. } =
                    read_record(&mut reader, &mut line).await?
                else {
                    anyhow::bail!("conversation injection index points to a different record");
                };
                injected.extend(memories);
            }
        }
        Ok(injected)
    }

    pub(crate) async fn append(&mut self, record: Record) -> Result<()> {
        ensure!(
            !self.shutdown.is_cancelled(),
            "conversation journal is shutting down"
        );
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await?;
        let before = file.metadata().await?.len();
        ensure!(
            before == self.index.bytes as u64,
            "conversation file changed outside its index"
        );

        let mut next = self.index;
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        next.record(&mut tx, &self.companion, &record, line.len())
            .await?;
        next.save(&mut tx, &self.companion).await?;
        if let Err(error) = async {
            file.write_all(&line).await?;
            file.sync_data().await
        }
        .await
        {
            if let Err(rollback) = async {
                file.set_len(before).await?;
                file.sync_data().await
            }
            .await
            {
                self.shutdown.cancel();
                return Err(rollback.into());
            }
            return Err(error.into());
        }
        // The file is durable first. A restart can index a complete, uncommitted tail.
        if let Err(error) = tx.commit().await {
            self.shutdown.cancel();
            return Err(error.into());
        }
        self.index = next;
        match record {
            Record::Entry { message, .. } => {
                if self.entries.len() == RECENT_PAGE {
                    self.entries.remove(0);
                }
                self.entries.push(message);
            }
            Record::Summary(summary) => self.summary = Some(summary),
            Record::Injection { .. } => {}
        }
        Ok(())
    }
}

async fn read_record(reader: &mut BufReader<File>, line: &mut Vec<u8>) -> Result<Record> {
    line.clear();
    reader.read_until(b'\n', line).await?;
    ensure!(
        line.last() == Some(&b'\n'),
        "incomplete indexed conversation record"
    );
    parse(line)
}

fn parse(line: &[u8]) -> Result<Record> {
    serde_json::from_slice(line).context("invalid conversation entry")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_core::mind::Receipt;
    use std::io::{BufWriter, Write as _};

    fn entry(position: usize, receipt: Option<Receipt>) -> Record {
        Record::Entry {
            message: Message {
                id: format!("message-{position}"),
                turn_id: format!("turn-{position}"),
                role: Role::User,
                text: format!("entry {position}"),
                time: 0,
            },
            receipt,
        }
    }

    fn write_record(file: &mut impl std::io::Write, record: &Record) -> Result<()> {
        serde_json::to_writer(&mut *file, record)?;
        file.write_all(b"\n")?;
        Ok(())
    }

    #[tokio::test]
    async fn large_indexed_journal_reopens_with_only_the_recent_page() -> Result<()> {
        const COUNT: usize = 2_000;
        const THROUGH: usize = 1_950;
        let root = tempfile::tempdir()?;
        let path = root.path().join("ene.jsonl");
        let mut file = BufWriter::new(std::fs::File::create(&path)?);
        for position in 0..COUNT {
            write_record(&mut file, &entry(position, None))?;
        }
        write_record(
            &mut file,
            &Record::Summary(Summary {
                through: 100,
                text: "earlier summary".into(),
            }),
        )?;
        write_record(
            &mut file,
            &Record::Summary(Summary {
                through: THROUGH as u64,
                text: "latest summary".into(),
            }),
        )?;
        file.flush()?;
        drop(file);
        let db = crate::store::open(root.path()).await?;
        let journal = Journal::open(
            path.clone(),
            "ene".into(),
            db.clone(),
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(journal.len(), COUNT);
        drop(journal);
        db.close().await;

        let db = crate::store::open(root.path()).await?;
        let journal = Journal::open(
            path.clone(),
            "ene".into(),
            db.clone(),
            CancellationToken::new(),
        )
        .await?;
        assert_eq!(journal.len(), COUNT);
        assert_eq!(journal.entries.len(), RECENT_PAGE);
        assert_eq!(
            journal.entries[0].text,
            format!("entry {}", COUNT - RECENT_PAGE)
        );
        assert_eq!(journal.unsummarized_start(), THROUGH);
        assert_eq!(
            journal.entries.last().map(|entry| entry.text.as_str()),
            Some("entry 1999")
        );
        let summary = journal.summary.as_ref().context("latest summary missing")?;
        assert_eq!(summary.through, THROUGH as u64);
        assert_eq!(summary.text, "latest summary");
        drop(journal);

        sqlx::query("INSERT INTO reflection_checkpoints VALUES('ene',?,'interrupted summary')")
            .bind(COUNT as i64)
            .execute(&db)
            .await?;
        let journal = Journal::open(path, "ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.entries.len(), RECENT_PAGE);
        assert_eq!(journal.unsummarized_start(), journal.len());
        let summary = journal.summary.context("recovered summary missing")?;
        assert_eq!(summary.through, COUNT as u64);
        assert_eq!(summary.text, "interrupted summary");
        Ok(())
    }

    #[tokio::test]
    async fn repeated_summary_failures_keep_the_journal_cache_bounded_after_restart() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let path = root.path().join("ene.jsonl");
        let db = crate::store::open(root.path()).await?;
        let count = 3 * RECENT_PAGE;
        let mut journal = Journal::open(
            path.clone(),
            "ene".into(),
            db.clone(),
            CancellationToken::new(),
        )
        .await?;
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
            }
            assert_eq!(journal.entries.len(), (position + 1).min(RECENT_PAGE));
        }
        assert!(journal.summary.is_none());
        drop(journal);

        let journal = Journal::open(path, "ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.entries.len(), RECENT_PAGE);
        assert_eq!(journal.len(), count);
        assert_eq!(journal.unsummarized_start(), 0);
        let reflection = journal
            .reflection_messages(2 * ("entry 0".len() + 128))
            .await?;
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
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open(
            root.path().join("ene.jsonl"),
            "ene".into(),
            db,
            CancellationToken::new(),
        )
        .await?;
        let text = "あいうえお".repeat(200);
        let mut first = entry(0, None);
        if let Record::Entry { message, .. } = &mut first {
            message.text.clone_from(&text);
        }
        journal.append(first).await?;
        for index in 1..6 {
            journal.append(entry(index, None)).await?;
        }
        let budget = 400;
        let messages = journal.reflection_messages(budget).await?;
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

    #[tokio::test]
    async fn reopening_indexes_a_durable_tail_and_trims_a_partial_line() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("ene.jsonl");
        let db = crate::store::open(root.path()).await?;
        let mut journal = Journal::open(
            path.clone(),
            "ene".into(),
            db.clone(),
            CancellationToken::new(),
        )
        .await?;
        journal.append(entry(0, None)).await?;
        drop(journal);

        let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
        write_record(
            &mut file,
            &entry(
                1,
                Some(Receipt {
                    key: "durable-request".into(),
                    fingerprint: "fingerprint".into(),
                }),
            ),
        )?;
        let complete = file.metadata()?.len();
        file.write_all(b"{")?;
        file.sync_data()?;
        drop(file);

        let mut journal =
            Journal::open(path.clone(), "ene".into(), db, CancellationToken::new()).await?;
        assert_eq!(journal.len(), 2);
        assert_eq!(std::fs::metadata(path)?.len(), complete);
        assert_eq!(
            journal
                .receipt("durable-request", "fingerprint")
                .await?
                .as_deref(),
            Some("message-1")
        );
        journal.append(entry(2, None)).await?;
        assert_eq!(journal.len(), 3);
        Ok(())
    }
}
