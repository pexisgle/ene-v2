use crate::store;
use anyhow::{Result, ensure};
use std::{fs, io, path::Path};

const MARKER: &str = "reset-history";
const JOURNALS: &str = "conversations";
const RETIRED: &str = "conversations-reset-pending";

pub(crate) fn request(state: &Path) -> Result<()> {
    let marker = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(state.join(MARKER))?;
    marker.sync_all()?;
    Ok(())
}

pub(super) async fn reset_pending(state: &Path, requested: bool) -> Result<()> {
    let marker = state.join(MARKER);
    if !requested && !marker.try_exists()? {
        return Ok(());
    }
    let journals = state.join(JOURNALS);
    let retired = state.join(RETIRED);
    let active = directory_exists(&journals)?;
    let staged = directory_exists(&retired)?;
    ensure!(
        !(active && staged),
        "both active and staged conversation logs exist"
    );
    let db = store::open(state).await?;
    if requested {
        request(state)?;
    }
    if active {
        fs::rename(&journals, &retired)?;
    }

    let mut tx = db.begin().await?;
    sqlx::raw_sql(
        "DELETE FROM records WHERE kind IN ('work','mind','acp_session');
         DELETE FROM memory_embeddings;
         DELETE FROM memories;
         DELETE FROM skills;
         DELETE FROM reflection_checkpoints;
         DELETE FROM journal_records;
         DELETE FROM journal_state;
         DELETE FROM receipts WHERE erased=0;",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    store::flush_erasure(&db).await?;
    db.close().await;

    if active || staged {
        fs::remove_dir_all(retired)?;
    }
    fs::remove_file(marker)?;
    Ok(())
}

fn directory_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_dir(),
                "expected a history directory"
            );
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_incompatible_database_cannot_stage_a_reset() -> Result<()> {
        let state = tempfile::tempdir()?;
        let path = state.path();
        let db = store::open(path).await?;
        sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00'")
            .execute(&db)
            .await?;
        db.close().await;
        fs::create_dir(path.join(JOURNALS))?;
        assert!(reset_pending(path, true).await.is_err());
        assert!(path.join(JOURNALS).is_dir());
        assert!(!path.join(RETIRED).exists());
        assert!(!path.join(MARKER).exists());
        Ok(())
    }

    #[tokio::test]
    async fn history_reset_removes_learned_data_and_leaves_settings() -> Result<()> {
        let state = tempfile::tempdir()?;
        let path = state.path();
        fs::create_dir(path.join(JOURNALS))?;
        fs::write(path.join(JOURNALS).join("ene.jsonl"), "old conversation")?;
        let db = store::open(path).await?;
        sqlx::raw_sql(
            "INSERT INTO records VALUES('mind','ene',1,'{}');
             INSERT INTO records VALUES('acp_session','resume-key',1,'\"old-session\"');
             INSERT INTO records VALUES('companion','ene',1,'{}');
             INSERT INTO journal_state VALUES('ene',10,1,0,NULL);
             INSERT INTO journal_records VALUES('ene',0,0,'turn','user','chat-key','hash','message');
             INSERT INTO receipts(key,fingerprint,response) VALUES('schedule-work:pending','hash','{\"memory\":{\"text\":\"private\"}}');
             INSERT INTO receipts(key,erased) VALUES('erased-memory',1);
             INSERT INTO schedules VALUES('keep','ene','queued work',NULL,'UTC',1),('future','ene','future schedule',NULL,'UTC',2);
             INSERT INTO schedule_deliveries(schedule_id,due,turn_id,ready_at,work_started) VALUES('keep',1,'started',1,1),('future',2,'pending',2,0);
             INSERT INTO records VALUES('work','w',1,'{\"companionId\":\"ene\",\"runs\":[{\"id\":\"r\"}]}');
             INSERT INTO receipts(key,fingerprint,response) VALUES('schedule-work:started','hash','{\"sessionId\":\"w\",\"id\":\"r\"}');",
        )
        .execute(&db)
        .await?;
        db.close().await;
        request(path)?;
        reset_pending(path, false).await?;
        reset_pending(path, false).await?;
        assert!(!path.join(JOURNALS).exists());
        assert!(!path.join(RETIRED).exists());

        let db = store::open(path).await?;
        let records = sqlx::query_scalar::<_, String>("SELECT kind FROM records")
            .fetch_all(&db)
            .await?;
        assert_eq!(records, ["companion"]);
        let indexed = sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT count(*) FROM journal_state) + (SELECT count(*) FROM journal_records)",
        )
        .fetch_one(&db)
        .await?;
        assert_eq!(indexed, 0);
        let receipts = sqlx::query_scalar::<_, String>("SELECT key FROM receipts")
            .fetch_all(&db)
            .await?;
        assert_eq!(receipts, ["erased-memory"]);
        let deliveries: Vec<(String, bool)> =
            sqlx::query_as("SELECT turn_id,work_started FROM schedule_deliveries ORDER BY turn_id")
                .fetch_all(&db)
                .await?;
        assert_eq!(
            deliveries,
            [("pending".into(), false), ("started".into(), true)]
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schedules")
                .fetch_one(&db)
                .await?,
            2
        );
        Ok(())
    }
}
