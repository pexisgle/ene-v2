//! Erasing the history. A marker is written first and removed last, so an erasure
//! the host was stopped in the middle of is finished at its next start.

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
        .chain(actor.floor.iter().map(|floor| &floor.companion))
        .cloned()
        .collect();
    for companion in companions {
        actor.cancel_turn(&companion).await;
        crate::voice::stop_speech(actor, &companion);
    }
    actor.cancel_work();
    actor.approvals.clear();
    actor.conversations = Default::default();
    let erased = delete(&actor.db).await;
    fs::remove_file(actor.state.join(MARKER))?;
    actor.announce_snapshot().await?;
    erased?;
    actor.emit(w::event::Payload::HistoryErased(Box::default()));
    Ok(())
}

async fn delete(db: &SqlitePool) -> Result<()> {
    let mut tx = db.begin().await?;
    crate::journal::forget(&mut tx, None).await?;
    crate::work::forget(&mut tx, None).await?;
    crate::memory::forget(&mut tx, None).await?;
    crate::skills::forget(&mut tx, None).await?;
    crate::inbox::forget(&mut tx, None).await?;
    tx.commit().await?;
    store::flush_erasure(db).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestHost, column, folder, until};

    #[tokio::test]
    async fn an_incompatible_database_cannot_stage_a_reset() -> Result<()> {
        let state = folder()?;
        let state = state.path();
        let db = store::open(state).await?;
        sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00'")
            .execute(&db)
            .await?;
        db.close().await;
        assert!(reset_pending(state, true).await.is_err());
        assert!(!state.join(MARKER).exists());
        Ok(())
    }

    #[tokio::test]
    async fn history_reset_removes_learned_data_and_leaves_settings() -> Result<()> {
        let state = folder()?;
        let state = state.path();
        let db = store::open(state).await?;
        store::put(&mut *db.acquire().await?, "ene", &w::Mind::default()).await?;
        store::put(&mut *db.acquire().await?, "ene", &w::Companion::default()).await?;
        sqlx::raw_sql(
            "INSERT INTO conversation_summaries VALUES('ene',10,'summary');
             INSERT INTO conversation_injections VALUES('ene','turn','memory',1);
             INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,message_id)
                 VALUES('ene',1,'m1','turn','user','message',0,'draft');
             INSERT INTO schedules VALUES('keep','ene','queued work',NULL,'UTC',1),('future','ene','future schedule',NULL,'UTC',2);
             INSERT INTO work_sessions VALUES('session','ene');
             INSERT INTO work_runs(id,session_id,instruction,state) VALUES('run','session','work','running');
             INSERT INTO agent_sessions VALUES('session','fixture',1,'kept');
             INSERT INTO skills VALUES('ene','skill','overview','steps');
             INSERT INTO inbox(id,companion_id,source,event,ready_at) VALUES
                 ('scheduled-turn','ene','keep',json_object('kind','schedule_due','instruction','queued work'),1),
                 ('work-turn','ene','run',json_object('kind','work_ended','ending','finished','report','done'),2);",
        )
        .execute(&db)
        .await?;
        db.close().await;
        request(state)?;
        reset_pending(state, false).await?;
        reset_pending(state, false).await?;

        let db = store::open(state).await?;
        let records = column::<String>(&db, "SELECT kind FROM records").await?;
        assert_eq!(records, ["companion"]);
        let learned = column::<i64>(
            &db,
            "SELECT (SELECT count(*) FROM conversation_summaries)
                  + (SELECT count(*) FROM conversation_messages)
                  + (SELECT count(*) FROM conversation_injections)
                  + (SELECT count(*) FROM skills)
                  + (SELECT count(*) FROM work_sessions)
                  + (SELECT count(*) FROM work_runs)
                  + (SELECT count(*) FROM agent_sessions)",
        )
        .await?;
        assert_eq!(learned, [0], "the runs go with their session");
        let waiting = column::<String>(&db, "SELECT id FROM inbox").await?;
        assert_eq!(
            waiting,
            ["scheduled-turn"],
            "a scheduled request outlives the history it never wrote"
        );
        assert_eq!(
            column::<i64>(&db, "SELECT count(*) FROM schedules").await?,
            [2]
        );
        Ok(())
    }

    #[tokio::test]
    async fn erasing_history_keeps_the_host_running_and_tells_every_client() -> Result<()> {
        const MESSAGE: &str = concat!(
            "INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,",
            "message_id) VALUES('ene',1,'m1','turn','user','message',0,'draft')"
        );
        const LEARNED: &str = concat!(
            "SELECT (SELECT count(*) FROM conversation_messages)",
            " + (SELECT count(*) FROM records WHERE kind='mind')"
        );
        let mut host = TestHost::new().await?;
        host.call(async move |actor| {
            store::put(&mut *actor.db.acquire().await?, "ene", &w::Mind::default()).await?;
            sqlx::query(MESSAGE).execute(&actor.db).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?;
        host.call(async |actor| erase(actor).await).await?;
        until(async || {
            Ok(match host.events.recv().await?.payload {
                Some(w::event::Payload::HistoryErased(_)) => Some(()),
                _ => None,
            })
        })
        .await?;
        let (messages, companions) = host
            .call(async move |actor| {
                let messages = column::<i64>(&actor.db, LEARNED).await?;
                Ok((messages, actor.settings().await.is_ok()))
            })
            .await?;
        assert_eq!(messages, [0]);
        assert!(companions);
        assert!(!host.state().join(MARKER).exists());
        assert!(!host.shutdown.is_cancelled());
        Ok(())
    }
}
