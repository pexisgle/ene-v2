use super::{Actor, Payload, Result, Work, store, w};

pub(super) fn session_status(session: &w::WorkSession, run_id: Option<&str>) -> w::WorkSession {
    let runs = run_id
        .and_then(|id| session.runs.iter().rev().find(|run| run.id == id))
        .map(|run| w::Run {
            id: run.id.clone(),
            outcome: run.outcome,
            started_at: run.started_at,
            ..Default::default()
        })
        .into_iter()
        .collect();
    w::WorkSession {
        id: session.id.clone(),
        companion_id: session.companion_id.clone(),
        device_id: session.device_id.clone(),
        closed: session.closed,
        runs,
        ..Default::default()
    }
}

pub(crate) fn active_work<'a>(work: impl Iterator<Item = &'a Work>) -> Vec<w::WorkSession> {
    let mut active: Vec<_> = work
        .filter_map(|work| {
            let running = work.active.as_ref()?;
            Some(session_status(&work.session, Some(&running.id)))
        })
        .collect();
    active.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    active
}

pub(super) async fn halt_session(actor: &mut Actor, session: &str, closed: bool) -> Result<()> {
    let Some(work) = actor.work.get_mut(session) else {
        return Ok(());
    };
    let active = work.active.take();
    if let Some(active) = &active {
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
    work.session.closed |= closed;
    let mut db = actor.db.acquire().await?;
    store::put(&mut db, "work", session, work.revision, &work.session).await?;
    let stopped = session_status(&work.session, active.as_ref().map(|run| run.id.as_str()));
    actor.work.remove(session);
    drop(db);
    actor.emit(Payload::Work(Box::new(stopped)));
    actor.announce_snapshot().await?;
    Ok(())
}
