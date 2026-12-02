use crate::store;
use anyhow::Result;
use std::{fs, path::Path};

const MARKER: &str = "reset-history";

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
    let db = store::open(state).await?;
    if requested {
        request(state)?;
    }

    let mut tx = db.begin().await?;
    sqlx::raw_sql(
        "DELETE FROM records WHERE kind IN ('work','mind','acp_session');
         DELETE FROM memory_embeddings;
         DELETE FROM memories;
         DELETE FROM skills;
         DELETE FROM reflection_checkpoints;
         DELETE FROM conversation_injections;
         DELETE FROM conversation_messages;
         DELETE FROM conversation_summaries;
         DELETE FROM receipts WHERE erased=0;",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    store::flush_erasure(&db).await?;
    db.close().await;

    fs::remove_file(marker)?;
    Ok(())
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
        assert!(reset_pending(path, true).await.is_err());
        assert!(!path.join(MARKER).exists());
        Ok(())
    }

    #[tokio::test]
    async fn history_reset_removes_learned_data_and_leaves_settings() -> Result<()> {
        let state = tempfile::tempdir()?;
        let path = state.path();
        let db = store::open(path).await?;
        sqlx::raw_sql(
            "INSERT INTO records VALUES('mind','ene',1,'{}');
             INSERT INTO records VALUES('acp_session','resume-key',1,'\"old-session\"');
             INSERT INTO records VALUES('companion','ene',1,'{}');
             INSERT INTO conversation_summaries VALUES('ene',10,'summary');
             INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,request_key,fingerprint) VALUES('ene',0,'m1','turn','user','message',0,'chat-key','hash');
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

        let db = store::open(path).await?;
        let records = sqlx::query_scalar::<_, String>("SELECT kind FROM records")
            .fetch_all(&db)
            .await?;
        assert_eq!(records, ["companion"]);
        let indexed = sqlx::query_scalar::<_, i64>(
            "SELECT (SELECT count(*) FROM conversation_summaries) + (SELECT count(*) FROM conversation_messages) + (SELECT count(*) FROM conversation_injections)",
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
