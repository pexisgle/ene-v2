use super::parse;
use anyhow::{Result, ensure};
use ene_core::mind::{Record, Role};
use sqlx::{FromRow, SqliteConnection, SqlitePool};
use std::io::SeekFrom;
use tokio::{
    fs::File,
    io::{AsyncBufReadExt as _, AsyncSeekExt as _, BufReader},
};

#[derive(Clone, Copy, Default, FromRow)]
pub(super) struct Index {
    #[sqlx(rename = "indexed_bytes")]
    pub(super) bytes: i64,
    pub(super) message_count: i64,
    pub(super) summary_through: i64,
    pub(super) summary_offset: Option<i64>,
}

impl Index {
    pub(super) async fn load(db: &SqlitePool, companion: &str) -> Result<Self> {
        Ok(sqlx::query_as(
            "SELECT indexed_bytes,message_count,summary_through,summary_offset
             FROM journal_state WHERE companion_id=?",
        )
        .bind(companion)
        .fetch_optional(db)
        .await?
        .unwrap_or_default())
    }

    pub(super) async fn save(&self, db: &mut SqliteConnection, companion: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO journal_state VALUES(?,?,?,?,?)
             ON CONFLICT(companion_id) DO UPDATE SET indexed_bytes=excluded.indexed_bytes,
              message_count=excluded.message_count,summary_through=excluded.summary_through,
              summary_offset=excluded.summary_offset",
        )
        .bind(companion)
        .bind(self.bytes)
        .bind(self.message_count)
        .bind(self.summary_through)
        .bind(self.summary_offset)
        .execute(db)
        .await?;
        Ok(())
    }

    pub(super) async fn record(
        &mut self,
        db: &mut SqliteConnection,
        companion: &str,
        record: &Record,
        size: usize,
    ) -> Result<()> {
        let offset = self.bytes;
        self.bytes += i64::try_from(size)?;
        let (position, turn, role, receipt, message_id) = match record {
            Record::Entry { message, receipt } => {
                let position = self.message_count;
                self.message_count += 1;
                (
                    Some(position),
                    message.turn_id.as_str(),
                    role_name(message.role),
                    receipt.as_ref(),
                    receipt.as_ref().map(|_| message.id.as_str()),
                )
            }
            Record::Injection { turn_id, .. } => (None, turn_id.as_str(), "injection", None, None),
            Record::Summary(summary) => {
                let through = i64::try_from(summary.through)?;
                ensure!(through <= self.message_count, "invalid summary boundary");
                ensure!(
                    self.summary_offset.is_none() || through > self.summary_through,
                    "nonmonotonic summary"
                );
                self.summary_through = through;
                self.summary_offset = Some(offset);
                return Ok(());
            }
        };
        sqlx::query("INSERT INTO journal_records VALUES(?,?,?,?,?,?,?,?)")
            .bind(companion)
            .bind(offset)
            .bind(position)
            .bind(turn)
            .bind(role)
            .bind(receipt.map(|receipt| &receipt.key))
            .bind(receipt.map(|receipt| &receipt.fingerprint))
            .bind(message_id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub(super) async fn recover_tail(
        &mut self,
        db: &SqlitePool,
        companion: &str,
        reader: &mut BufReader<File>,
    ) -> Result<()> {
        reader.seek(SeekFrom::Start(self.bytes as u64)).await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).await? != 0 {
            if line.last() != Some(&b'\n') {
                reader.get_ref().set_len(self.bytes as u64).await?;
                break;
            }
            self.record(&mut tx, companion, &parse(&line)?, line.len())
                .await?;
            line.clear();
        }
        reader.get_ref().sync_data().await?;
        self.save(&mut tx, companion).await?;
        tx.commit().await?;
        Ok(())
    }
}

pub(super) const fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Trigger => "trigger",
    }
}
