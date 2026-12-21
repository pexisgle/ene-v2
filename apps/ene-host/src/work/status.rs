use super::{Actor, Result, store, w};

pub(super) async fn halt_session(actor: &mut Actor, session: &str) -> Result<()> {
    let Some(work) = actor.work.get_mut(session) else {
        return Ok(());
    };
    if let Some(active) = work.active.take() {
        active.cancel.cancel();
        actor
            .approvals
            .pending
            .retain(|_, pending| pending.card.run_id != active.id);
    }
    for run in &mut work.session.runs {
        if matches!(
            run.outcome.as_known(),
            Some(w::Outcome::Running | w::Outcome::Unspecified)
        ) {
            run.outcome = w::Outcome::Stopped.into();
            run.report = "作業を中断しました。実行済みの変更は元に戻りません。".into();
        }
    }
    let mut db = actor.db.acquire().await?;
    store::put(&mut db, "work", session, &work.session).await?;
    actor.work.remove(session);
    drop(db);
    actor.announce_snapshot().await?;
    Ok(())
}
