//! Delegated work: what a companion does in the background, from the instruction to
//! the report it ends with. A session takes one instruction at a time.

pub(crate) mod harness;
mod runner;
pub(crate) mod runs;

pub(crate) use runs::{busy, forget, recent};

use runner::run_work;

use crate::{
    actor::{Actor, id, now},
    approval::Operation,
    error::{ApiError, conflict, denied, invalid, missing, refusal},
    inbox,
};
use anyhow::Result;
use ene_core::{
    event::{Ending, Event},
    policy::Scope,
};
use ene_rpc::{self as w, event::Payload, model_selection::Role};
use runs::State;
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

/// How many instructions one session may have waiting.
const QUEUE_LIMIT: i64 = 16;

/// How long a run may go without reporting progress before the person is told.
const STALL: Duration = Duration::from_secs(120);

/// A run in flight, keyed by its session in `Actor::work`. Everything else about
/// it is in the database.
pub(crate) struct InFlight {
    /// The run, and the companion it is for.
    operation: Operation,
    last_activity: Instant,
    warned: bool,
}

impl InFlight {
    /// A run that has just started, and reports no stall yet.
    pub(crate) fn started(operation: Operation) -> Self {
        Self {
            operation,
            last_activity: Instant::now(),
            warned: false,
        }
    }

    /// Whether this is `run` of `companion`, and still going.
    fn is(&self, companion: &str, run: &str) -> bool {
        self.operation.companion == companion
            && self.operation.scope.id() == run
            && !self.operation.cancel.is_cancelled()
    }
}

/// What a submitted instruction tells the client to follow.
#[derive(Serialize)]
pub(crate) struct Submitted {
    pub(crate) run: String,
    pub(crate) session: String,
}

impl Actor {
    /// Reports every run the last host stopped in the middle of, once: the
    /// outcome and its report are one write, so a second start finds the run
    /// settled and says nothing again.
    pub(crate) async fn restore_work(&mut self) -> Result<()> {
        let mut tx = self.db.begin().await?;
        for (run, companion) in runs::cut_off(&mut tx).await? {
            inbox::push(
                &mut tx,
                &companion,
                &run,
                &Event::WorkEnded {
                    ending: Ending::Unknown,
                    report: runs::CUT_OFF_REPORT.into(),
                },
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Queues one instruction, starting it when the session has nothing in
    /// flight. An empty `session` starts a new one.
    pub(crate) async fn submit_work(
        &mut self,
        companion: &str,
        session: &str,
        instruction: String,
        schedule_turn: Option<&str>,
    ) -> Result<Submitted> {
        let mut tx = self.db.begin().await?;
        // A scheduled request starts its work once, however often its turn
        // asks: the entry that requested it is what says it has not yet.
        if let Some(turn) = schedule_turn
            && !inbox::take(&mut tx, turn).await?
        {
            return Err(conflict("this scheduled request already started its work"));
        }
        if instruction.trim().is_empty() || instruction.len() > 12_000 {
            return Err(invalid("invalid work instruction"));
        }
        let companion = self.companion(companion).await?;
        let session = if session.is_empty() {
            id()
        } else {
            session.to_owned()
        };
        crate::configuration::identifier(&session)?;
        let owner = runs::owner(&mut tx, &session).await?;
        if owner.as_deref().is_some_and(|owner| owner != companion.id) {
            return Err(denied("work belongs to another companion"));
        }
        if runs::waiting_in(&mut tx, &session).await? >= QUEUE_LIMIT {
            return Err(conflict("work queue is full"));
        }
        if owner.is_none() {
            runs::add_session(&mut tx, &session, &companion.id).await?;
        }
        let run = runs::add_run(&mut tx, &session, &instruction).await?;
        tx.commit().await?;
        if !self.work.contains_key(&session) {
            // The queue is durable. The next tick retries a failed start.
            let _queued = self.start_work(&session).await;
        }
        Ok(Submitted { run, session })
    }

    async fn start_work(&mut self, session: &str) -> Result<()> {
        let mut db = self.db.acquire().await?;
        let Some(queued) = runs::next_queued(&mut db, session).await? else {
            return Ok(());
        };
        let Some(owner) = runs::owner(&mut db, session).await? else {
            return Err(missing("work session unavailable"));
        };
        let companion = self.companion(&owner).await?;
        let binding = self.assigned(Some(&companion), Role::Work).await;
        let history = runs::history(&mut db, session, &queued.id).await?;
        runs::start(&mut db, &queued.id, now()).await?;
        drop(db);
        let cancel = self.host.shutdown.child_token();
        let run = queued.id.clone();
        let operation = Operation::run(&owner, &run, queued.instruction, cancel);
        self.work
            .insert(session.to_owned(), InFlight::started(operation.clone()));
        let host = self.host.clone();
        let session = session.to_owned();
        self.jobs.spawn(async move {
            let result =
                Arc::new(Box::pin(run_work(&host, &operation, binding, &history, &session)).await);
            // The end of a run is written once it is reached. A write that fails
            // is tried again, since a run must not stay in flight forever.
            loop {
                let (job_session, job_run, result) = (session.clone(), run.clone(), result.clone());
                if host
                    .call(async move |actor| {
                        actor.finish_work(&job_session, &job_run, &result).await
                    })
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::select! {
                    () = host.shutdown.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
        Ok(())
    }

    /// The one writer of a run's end: what it reached, what it reports and the
    /// event its companion is told are one write.
    async fn finish_work(
        &mut self,
        session: &str,
        run: &str,
        result: &Result<String>,
    ) -> Result<()> {
        // A host that is stopping keeps the run as it is: the next start
        // reports it as cut off.
        if self.host.shutdown.is_cancelled() {
            return Ok(());
        }
        // A finish for a run that is not the one in flight changes nothing.
        let Some(running) = self.work.get(session) else {
            return Ok(());
        };
        if running.operation.scope.id() != run {
            return Ok(());
        }
        let companion = running.operation.companion.clone();
        let stopped = running.operation.cancel.is_cancelled();
        let (state, report) = match result {
            Ok(report) => (State::Completed, report.clone()),
            Err(_) if stopped => (State::Stopped, runs::STOPPED_REPORT.to_owned()),
            Err(failure) => failed_run(failure),
        };
        let mut tx = self.db.begin().await?;
        runs::end(&mut tx, run, state, &report).await?;
        if !stopped {
            // The person stopped it themself: nobody has to be told.
            inbox::push(
                &mut tx,
                &companion,
                run,
                &Event::WorkEnded {
                    ending: ending(state),
                    report: report.clone(),
                },
            )
            .await?;
        }
        tx.commit().await?;
        self.work.remove(session);
        // The run is over: what a person allowed for it goes with it, and the
        // cards it left are answered no.
        if self.approvals.end(&companion, &Scope::Run(run.to_owned())) {
            self.announce_snapshot().await?;
        }
        Ok(())
    }

    /// Stops every instruction of a session, the one in flight included. It is
    /// cancelled first, so a stop never waits for the disk.
    pub(crate) async fn stop_session(
        &mut self,
        session: &str,
        companion: Option<&str>,
    ) -> Result<()> {
        let mut db = self.db.acquire().await?;
        let owner = runs::owner(&mut db, session).await?;
        // Reporting success here would hide a wrong ID from the model.
        let stopping = owner.is_some() && runs::busy_session(&mut db, session).await?;
        if !stopping {
            return Err(missing(
                "no running work has this session ID; check it with list",
            ));
        }
        if companion.is_some_and(|companion| owner.as_deref() != Some(companion)) {
            return Err(denied("work belongs to another companion"));
        }
        if let Some(running) = self.work.get(session) {
            running.operation.cancel.cancel();
        }
        // The run in flight is saved as stopped when it unwinds.
        runs::stop_waiting(&mut db, session, runs::STOPPED_REPORT).await?;
        Ok(())
    }

    pub(crate) async fn tick_work(&mut self) {
        let sessions = match self.db.acquire().await {
            Ok(mut db) => runs::startable(&mut db).await,
            Err(error) => Err(error.into()),
        };
        for session in sessions.unwrap_or_else(|error| {
            tracing::warn!(%error, "queued work could not be read");
            Vec::new()
        }) {
            if self.start_work(&session).await.is_err() {
                tracing::warn!("queued work could not start");
            }
        }
        // A run waiting on the person has not stalled: the wait is theirs.
        let mut notices = Vec::new();
        for running in self.work.values_mut() {
            let Operation {
                companion, scope, ..
            } = &running.operation;
            if self.approvals.waits_for(companion, scope) {
                running.last_activity = Instant::now();
                continue;
            }
            if !running.warned && running.last_activity.elapsed() >= STALL {
                running.warned = true;
                notices.push(running.operation.companion.clone());
            }
        }
        // The person is told once; the companion reads it in every prompt for as
        // long as it holds.
        for companion in notices {
            self.emit(Payload::WorkStalled(Box::new(w::WorkStalled {
                companion_id: companion,
                ..Default::default()
            })));
        }
    }

    /// Whether `run` of `companion` is the one in flight, and still allowed to
    /// act for it.
    pub(crate) fn is_running(&self, companion: &str, run: &str) -> bool {
        self.work.values().any(|running| running.is(companion, run))
    }

    /// The sessions of this companion that have stalled, as its next prompt says
    /// it. This is read from the runs themselves, so it holds until one reports
    /// progress or ends.
    pub(crate) fn stalled(&self, companion: &str) -> Vec<String> {
        self.work
            .iter()
            .filter(|(_, running)| running.warned && running.operation.companion == companion)
            .map(|(session, _)| {
                format!(
                    "[Work status] Session {session} has not reported progress for over 2 minutes."
                )
            })
            .collect()
    }

    /// Marks a work run as active, which clears a pending stall warning.
    pub(crate) fn touch_work(&mut self, scope: &Scope) -> bool {
        let Some(running) = self
            .work
            .values_mut()
            .find(|running| running.operation.scope == *scope)
        else {
            return false;
        };
        running.last_activity = Instant::now();
        running.warned = false;
        true
    }

    /// Stops every run in flight, so nothing begun before an erasure is saved
    /// after it.
    pub(crate) fn cancel_work(&mut self) {
        for (_, running) in self.work.drain() {
            running.operation.cancel.cancel();
        }
    }
}

/// How a run that failed on its own is saved. An unknown outcome is told apart:
/// what it changed may or may not have happened.
fn failed_run(failure: &anyhow::Error) -> (State, String) {
    // Only the error chain reaches the log: tool failures carry fixed text,
    // provider failures only their status.
    tracing::warn!(error = format!("{failure:#}"), "work run failed");
    let error = failure.downcast_ref::<ApiError>();
    let state = if error.is_some_and(|error| error.0 == connectrpc::ErrorCode::Unknown) {
        State::Unknown
    } else {
        State::Failed
    };
    let report = refusal(failure).unwrap_or(runs::FAILED_REPORT.into());
    (state, report.into_owned())
}

/// What the companion is told a run ended as.
fn ending(state: State) -> Ending {
    match state {
        State::Completed => Ending::Finished,
        State::Unknown => Ending::Unknown,
        _ => Ending::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, accept_writes, column, refuse_writes, running};
    use anyhow::Context as _;
    use ene_core::policy::{Grant, PermissionIntent};
    use serde_json::Map;

    /// The state the database keeps for a run.
    async fn state(db: &sqlx::SqlitePool, run: &str) -> Result<String> {
        Ok(sqlx::query_scalar("SELECT state FROM work_runs WHERE id=?")
            .bind(run)
            .fetch_one(db)
            .await?)
    }

    /// The end of a run that worked.
    fn done() -> Result<String> {
        Ok("done".into())
    }

    /// The end of a run the person stopped.
    fn cancelled() -> Result<String> {
        Err(denied("work cancelled"))
    }

    /// A run whose end cannot be written stays in flight, so the next attempt
    /// writes it and a start that fails leaves the instruction queued.
    #[tokio::test]
    async fn a_start_or_a_finish_that_fails_can_be_retried() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        refuse_writes(&actor.db, "UPDATE ON work_runs").await?;
        let submitted = actor
            .submit_work("ene", "retry", "check a fixture".into(), None)
            .await?;
        assert!(
            !actor.work.contains_key("retry"),
            "a start that failed leaves nothing in flight"
        );
        assert_eq!(state(&actor.db, &submitted.run).await?, "queued");

        accept_writes(&actor.db).await?;
        actor.tick_work().await;
        assert!(
            actor.is_running("ene", &submitted.run),
            "the tick started it"
        );
        assert_eq!(state(&actor.db, &submitted.run).await?, "running");

        refuse_writes(&actor.db, "UPDATE ON work_runs").await?;
        assert!(
            actor
                .finish_work("retry", &submitted.run, &done())
                .await
                .is_err()
        );
        assert!(
            actor.work.contains_key("retry"),
            "the run stays in flight for the next attempt"
        );
        assert_eq!(state(&actor.db, &submitted.run).await?, "running");

        accept_writes(&actor.db).await?;
        actor.finish_work("retry", &submitted.run, &done()).await?;
        assert_eq!(state(&actor.db, &submitted.run).await?, "completed");
        assert!(!actor.work.contains_key("retry"), "the run is over");
        Ok(())
    }

    /// The end of a run and the event it leaves are one write: an inbox that
    /// cannot take the event leaves the run in flight.
    #[tokio::test]
    async fn a_report_that_cannot_be_queued_leaves_the_finished_run_active() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let operation = running(actor, "session", "ene").await?;
        let run = operation.scope.id();
        refuse_writes(&actor.db, "INSERT ON inbox").await?;
        assert!(actor.finish_work("session", run, &done()).await.is_err());
        assert!(
            actor.work.contains_key("session"),
            "the run stays in flight for the next attempt"
        );
        assert_eq!(
            state(&actor.db, run).await?,
            "running",
            "nothing of the end was saved"
        );
        accept_writes(&actor.db).await?;
        actor.finish_work("session", run, &done()).await?;
        assert!(!actor.work.contains_key("session"), "the run is over");
        assert_eq!(
            column::<String>(&actor.db, "SELECT source FROM inbox").await?,
            [run],
            "the report the person must hear is kept"
        );
        Ok(())
    }

    /// A stalled run is told to the person once, and the companion reads it
    /// until the run reports progress or ends.
    #[tokio::test]
    async fn a_stall_is_told_to_the_person_once_and_read_until_it_ends() -> Result<()> {
        let mut actor = TestActor::new().await?;
        let operation = running(&mut actor, "session", "ene").await?;
        let running = actor.work.get_mut("session").context("work missing")?;
        running.last_activity = Instant::now() - Duration::from_secs(121);
        assert!(actor.stalled("ene").is_empty(), "nothing was told yet");
        let mut events = actor.events.subscribe();
        actor.tick_work().await;
        actor.tick_work().await;
        let mut told = 0;
        while let Ok(event) = events.try_recv() {
            told += usize::from(matches!(
                event.payload,
                Some(ene_rpc::event::Payload::WorkStalled(_))
            ));
        }
        assert_eq!(told, 1, "the person is told once");
        assert_eq!(actor.stalled("ene").len(), 1);
        assert_eq!(actor.stalled("ene").len(), 1, "reading it keeps it");
        assert!(actor.stalled("other").is_empty(), "the run is not theirs");
        assert!(actor.touch_work(&operation.scope), "the run moved again");
        assert!(actor.stalled("ene").is_empty(), "the notice is cleared");
        actor.work.remove("session");
        assert!(
            actor.stalled("ene").is_empty(),
            "an ended run is not stalled"
        );
        Ok(())
    }

    /// A finished or stopped run takes its run grant and its cards with it.
    #[tokio::test]
    async fn an_ended_run_takes_its_grant_and_its_cards_with_it() -> Result<()> {
        for stopped in [false, true] {
            let actor = &mut TestActor::new().await?;
            let operation = running(actor, "session", "ene").await?;
            let run = operation.scope.id();
            let intent = PermissionIntent::new("workspace/local", "work.write", Map::new())?;
            let grant = Grant::of("ene", &operation.scope, &intent);
            actor.approvals.allow(grant.clone());
            let answered = crate::approval::ask(actor, &operation, intent).await?;
            if stopped {
                actor.stop_session("session", None).await?;
                actor.finish_work("session", run, &cancelled()).await?;
            } else {
                actor.finish_work("session", run, &done()).await?;
            }
            assert!(
                !actor.approvals.allows(&grant),
                "the run's grant ends with it"
            );
            assert!(answered.await.is_err(), "a card it left is answered no");
        }
        Ok(())
    }

    /// A stop cancels the run before it touches the disk, so a write that fails
    /// leaves the stop to be tried again.
    #[tokio::test]
    async fn a_failed_stop_cancels_immediately_and_can_be_retried() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let operation = running(actor, "session", "ene").await?;
        let run = operation.scope.id();
        let mut db = actor.db.acquire().await?;
        let queued = runs::add_run(&mut db, "session", "the next instruction").await?;
        drop(db);
        refuse_writes(&actor.db, "UPDATE ON work_runs").await?;
        assert!(actor.stop_session("session", None).await.is_err());
        assert!(
            operation.cancel.is_cancelled(),
            "the stop waits for no disk"
        );
        assert!(!actor.is_running("ene", run));
        assert_eq!(
            state(&actor.db, &queued).await?,
            "queued",
            "nothing of the stop was saved"
        );

        accept_writes(&actor.db).await?;
        actor.stop_session("session", None).await?;
        actor.finish_work("session", run, &cancelled()).await?;
        assert_eq!(state(&actor.db, &queued).await?, "stopped");
        assert_eq!(state(&actor.db, run).await?, "stopped");
        // A finished session is an error, so a wrong ID is visible.
        assert!(actor.stop_session("session", None).await.is_err());
        assert!(actor.stop_session("unknown", None).await.is_err());
        Ok(())
    }

    /// A run stopped by the person is written as stopped and tells the
    /// companion nothing: they stopped it themself.
    #[tokio::test]
    async fn a_stopped_run_tells_the_companion_nothing() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let operation = running(actor, "session", "ene").await?;
        let run = operation.scope.id();
        actor.stop_session("session", Some("ene")).await?;
        actor.finish_work("session", run, &cancelled()).await?;
        assert_eq!(state(&actor.db, run).await?, "stopped");
        let runs = runs::all(&mut *actor.db.acquire().await?).await?;
        assert_eq!(runs[0].report, runs::STOPPED_REPORT);
        assert_eq!(
            column::<i64>(&actor.db, "SELECT count(*) FROM inbox").await?,
            [0],
            "the person stopped it themself"
        );
        Ok(())
    }

    /// A host that is stopping writes nothing: the next start reports the run.
    #[tokio::test]
    async fn a_run_is_left_as_it_was_when_the_host_stops() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let operation = running(actor, "session", "ene").await?;
        let run = operation.scope.id();
        actor.host.shutdown.cancel();
        actor.finish_work("session", run, &done()).await?;
        assert_eq!(
            state(&actor.db, run).await?,
            "running",
            "nothing is written while the host stops"
        );
        assert_eq!(
            column::<i64>(&actor.db, "SELECT count(*) FROM inbox").await?,
            [0]
        );
        Ok(())
    }

    /// Two sessions of one companion run at the same time; one session runs one
    /// instruction at a time.
    #[tokio::test]
    async fn two_sessions_run_at_once_and_one_session_runs_one_instruction() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let first = running(actor, "first", "ene").await?;
        let first_run = first.scope.id();
        let second = running(actor, "second", "ene").await?;
        let second_run = second.scope.id();
        assert!(actor.is_running("ene", first_run));
        assert!(
            actor.is_running("ene", second_run),
            "another session runs at the same time"
        );

        let mut db = actor.db.acquire().await?;
        let queued = runs::add_run(&mut db, "first", "the next instruction").await?;
        assert!(
            runs::startable(&mut db).await?.is_empty(),
            "a session with a run in flight starts nothing else"
        );
        assert_eq!(
            state(&actor.db, &queued).await?,
            "queued",
            "the queued instruction waits"
        );
        drop(db);

        // The first session's run ends; the next tick starts what waited in it.
        actor.finish_work("first", first_run, &done()).await?;
        actor.tick_work().await;
        assert_eq!(state(&actor.db, &queued).await?, "running");
        assert_eq!(
            state(&actor.db, second_run).await?,
            "running",
            "the other session was left alone"
        );
        Ok(())
    }

    /// The companion reads why its work failed, and nothing of a failure the host
    /// does not know.
    #[test]
    fn a_failed_run_reports_its_reason_and_no_other_detail() {
        let limited = crate::error::reject(crate::error::Reason::ProviderRateLimited);
        assert_eq!(
            failed_run(&limited.context("asking the model")),
            (State::Failed, "provider rate limit reached".to_owned())
        );
        let unknown = anyhow::anyhow!("socket 10.0.0.1 closed");
        assert_eq!(
            failed_run(&unknown),
            (State::Failed, runs::FAILED_REPORT.to_owned())
        );
    }
}
