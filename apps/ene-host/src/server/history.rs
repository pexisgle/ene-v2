use crate::{actor::Actor, store};
use anyhow::Result;
use ene_rpc as w;
use sqlx::SqlitePool;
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
    delete(&db).await?;
    db.close().await;
    fs::remove_file(marker)?;
    Ok(())
}

/// Erases every companion's conversations, work, memories, minds and skills
/// while the host runs; characters, settings, schedules and the audit log stay.
///
/// Everything in flight is stopped and forgotten first. The answers that are
/// still on their way find their turn, run or reflection gone and are dropped,
/// so nothing begun before the erasure is saved after it.
pub(crate) async fn erase(actor: &mut Actor) -> Result<()> {
    request(&actor.state)?;
    let companions: Vec<String> = actor
        .conversations
        .turns
        .keys()
        .chain(actor.speech.speaking.keys())
        .chain(actor.character_reactions.keys())
        .cloned()
        .collect();
    for companion in companions {
        actor.cancel_turn(&companion).await;
        crate::voice::stop_speech(actor, &companion);
    }
    for (_, work) in actor.work.drain() {
        if let Some(run) = work.active {
            run.cancel.cancel();
        }
    }
    actor.approvals.revision += 1;
    for (_, pending) in std::mem::take(&mut actor.approvals.pending) {
        let _closed = pending.response.send(false);
    }
    actor.conversations = Default::default();
    actor.talked.clear();
    let erased = delete(&actor.db).await;
    fs::remove_file(actor.state.join(MARKER))?;
    actor.emit(w::event::Payload::HistoryErased(Box::default()));
    actor.announce_snapshot().await?;
    erased
}

async fn delete(db: &SqlitePool) -> Result<()> {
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
         DELETE FROM inbox WHERE json_extract(event,'$.kind')<>'schedule_due';",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    store::flush_erasure(db).await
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
             INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,message_id) VALUES('ene',0,'m1','turn','user','message',0,'draft');
             INSERT INTO schedules VALUES('keep','ene','queued work',NULL,'UTC',1),('future','ene','future schedule',NULL,'UTC',2);
             INSERT INTO inbox(id,companion_id,source,event,ready_at) VALUES
                 ('scheduled-turn','ene','keep',json_object('kind','schedule_due','instruction','queued work'),1),
                 ('work-turn','ene','run',json_object('kind','work_ended','ending','finished','report','done'),2);
             INSERT INTO records VALUES('work','w',1,'{\"companionId\":\"ene\",\"runs\":[{\"id\":\"r\"}]}');",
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
        let waiting: Vec<String> = sqlx::query_scalar("SELECT id FROM inbox")
            .fetch_all(&db)
            .await?;
        assert_eq!(
            waiting,
            ["scheduled-turn"],
            "a scheduled request outlives the history it never wrote"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schedules")
                .fetch_one(&db)
                .await?,
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn erasing_history_keeps_the_host_running_and_tells_every_client() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        let mut events = host
            .call(|actor| {
                Box::pin(async move {
                    sqlx::raw_sql(
                        "INSERT INTO records VALUES('mind','ene',1,'{}');
                         INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,message_id) VALUES('ene',0,'m1','turn','user','message',0,'draft');",
                    )
                    .execute(&actor.db)
                    .await?;
                    Ok(actor.events.subscribe())
                })
            })
            .await?;
        host.call(|actor| Box::pin(erase(actor))).await?;
        let erased = loop {
            if let Some(w::event::Payload::HistoryErased(_)) = events.recv().await?.payload {
                break true;
            }
        };
        assert!(erased);
        let (messages, companions) = host
            .call(|actor| {
                Box::pin(async move {
                    let messages: i64 = sqlx::query_scalar(
                        "SELECT (SELECT count(*) FROM conversation_messages) + (SELECT count(*) FROM records WHERE kind='mind')",
                    )
                    .fetch_one(&actor.db)
                    .await?;
                    Ok((messages, actor.settings().await.is_ok()))
                })
            })
            .await?;
        assert_eq!(messages, 0);
        assert!(companions);
        assert!(!state.path().join(MARKER).exists());
        assert!(!host.shutdown.is_cancelled());
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
