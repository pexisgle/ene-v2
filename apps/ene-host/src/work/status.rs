use super::{Work, w};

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
