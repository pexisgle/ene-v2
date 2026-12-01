use crate::store;
use anyhow::{Result, ensure};
use sqlx::{Connection as _, SqliteConnection};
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

pub(super) async fn reset_pending(state: &Path) -> Result<()> {
    let marker = state.join(MARKER);
    if !marker.try_exists()? {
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
    if active {
        fs::rename(&journals, &retired)?;
    }

    let db = store::open(state).await?;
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

    reset_legacy_history(state).await?;
    if active || staged {
        fs::remove_dir_all(retired)?;
    }
    fs::remove_file(marker)?;
    Ok(())
}

async fn reset_legacy_history(state: &Path) -> Result<()> {
    let database = state.join("host.sqlite3");
    match fs::symlink_metadata(&database) {
        Ok(metadata) => ensure!(metadata.is_file(), "expected a legacy database file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return remove_legacy_journals(state);
        }
        Err(error) => return Err(error.into()),
    }
    let mut db = SqliteConnection::connect_with(&store::write_options(&database)).await?;
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::raw_sql(
        "DELETE FROM memory_edges;
         DELETE FROM memory_injections;
         DELETE FROM mind_operations;
         DELETE FROM memories;
         INSERT INTO memories_fts(memories_fts) VALUES('rebuild');
         DELETE FROM device_operations;
         DELETE FROM approval_requests;
         DELETE FROM work_runs;
         DELETE FROM work_sessions;
         DELETE FROM skills;",
    )
    .execute(&mut *tx)
    .await?;
    let empty_mind = serde_json::json!({
        "emotion": {"schema": "ene.emotion.v1", "json": {}},
        "relationships": {"schema": "ene.relationships.v1", "json": []},
        "tendencies": {"schema": "ene.tendencies.v1", "json": []},
        "concerns": {"schema": "ene.concerns.v1", "json": []}
    });
    sqlx::query("UPDATE companions SET state=?, state_revision=state_revision+1 WHERE state<>?")
        .bind(sqlx::types::Json(&empty_mind))
        .bind(sqlx::types::Json(&empty_mind))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    store::flush_erasure(&mut db).await?;
    db.close().await?;
    remove_legacy_journals(state)
}

fn remove_legacy_journals(state: &Path) -> Result<()> {
    for name in ["rig", "rig-reset-pending"] {
        let path = state.join(name);
        if directory_exists(&path)? {
            fs::remove_dir_all(path)?;
        }
    }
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
    async fn history_reset_removes_learned_data_and_leaves_settings() -> Result<()> {
        let state = tempfile::tempdir()?;
        let path = state.path();
        fs::create_dir(path.join(JOURNALS))?;
        fs::write(path.join(JOURNALS).join("ene.jsonl"), "old conversation")?;
        let db = sqlx::SqlitePool::connect_with(
            store::write_options(&path.join("ene-v2.sqlite")).create_if_missing(true),
        )
        .await?;
        sqlx::migrate!().run_to(6, &db).await?;
        sqlx::raw_sql(
            "INSERT INTO records VALUES('mind','ene',1,'{}');
             INSERT INTO records VALUES('acp_session','resume-key',1,'\"old-session\"');
             INSERT INTO records VALUES('companion','ene',1,'{}');
             INSERT INTO journal_state VALUES('ene',10,1,0,NULL);
             INSERT INTO journal_records VALUES('ene',0,0,'turn','user','chat-key','hash','message');
             INSERT INTO receipts(key,fingerprint,response) VALUES('schedule-work:pending','hash','{\"memory\":{\"text\":\"private\"}}');
             INSERT INTO receipts(key,erased) VALUES('erased-memory',1);
             INSERT INTO schedules VALUES('keep','ene','queued work',NULL,'UTC',1),('future','ene','future schedule',NULL,'UTC',2);
             INSERT INTO schedule_deliveries(schedule_id,due,turn_id,ready_at) VALUES('keep',1,'started',1),('future',2,'pending',2);
             INSERT INTO records VALUES('work','w',1,'{\"companionId\":\"ene\",\"runs\":[{\"id\":\"r\"}]}');
             INSERT INTO receipts(key,fingerprint,response) VALUES('schedule-work:started','hash','{\"sessionId\":\"w\",\"id\":\"r\"}');",
        )
        .execute(&db)
        .await?;
        db.close().await;
        request(path)?;
        reset_pending(path).await?;
        reset_pending(path).await?;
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
