use super::{Actor, Result, store, w};

pub(super) async fn halt_session(actor: &mut Actor, session: &str) -> Result<()> {
    let Some(work) = actor.work.get_mut(session) else {
        return Ok(());
    };
    let companion = work.session.companion_id.clone();
    let ending = work.active.take();
    if let Some(active) = &ending {
        active.cancel.cancel();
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
    // The interrupted run is over: what a person allowed for it and the cards
    // it left go, so nothing waits for an answer that no longer matters.
    if let Some(active) = ending {
        actor.approvals.revoke(&companion, &active.id);
    }
    actor.announce_snapshot().await?;
    Ok(())
}
