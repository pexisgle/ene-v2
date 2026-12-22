pub(crate) mod harness;
mod runner;
mod status;

use runner::run_work;
use status::halt_session;

use crate::{
    actor::{Actor, Host, Turn, id, now},
    approval::Operation,
    error::{conflict, denied, invalid, missing},
    mcp::Mcp,
    model::{Ask, Models, truncate},
    store,
};
use anyhow::{Context, Result, ensure};
use ene_core::{
    mind::Prompt,
    policy::{PermissionIntent, Risk},
};
use ene_rpc::{self as w, model_selection::Role};
use serde_json::Value;
use std::{collections::hash_map::Entry, sync::Arc, time::Duration};
use tokio::time::Instant;

pub(crate) struct Work {
    pub session: w::WorkSession,
    pub active: Option<Turn>,
    last_activity: Instant,
    warned: bool,
}

impl Work {
    fn new(session: w::WorkSession) -> Self {
        Self {
            session,
            active: None,
            last_activity: Instant::now(),
            warned: false,
        }
    }
}

/// Records the device that owns a work session the first time it starts.
fn bind_device(session: &mut w::WorkSession, requested: &str, active: Option<&str>) {
    if !session.device_id.is_empty() {
        return;
    }
    session.device_id = match requested.trim() {
        "" => active.unwrap_or_default().to_owned(),
        requested => requested.to_owned(),
    };
}

impl Actor {
    pub(crate) async fn restore_work(&mut self) -> Result<()> {
        let mut db = self.db.acquire().await?;
        let rows = sqlx::query_as::<_, (String, sqlx::types::Json<w::WorkSession>)>(
            "SELECT id,body FROM records WHERE kind='work'",
        )
        .fetch_all(&mut *db)
        .await?;
        for (id, body) in rows {
            let mut session = body.0;
            let mut changed = false;
            for run in &mut session.runs {
                if run.outcome == w::Outcome::Running {
                    run.outcome = w::Outcome::Unknown.into();
                    run.report = "ホストが再起動したため、完了を確認できません。".into();
                    changed = true;
                }
            }
            if changed {
                store::put(&mut db, "work", &id, &session).await?;
            }
            if session
                .runs
                .iter()
                .any(|run| run.outcome == w::Outcome::Unspecified)
            {
                self.work.insert(id, Work::new(session));
            }
        }
        Ok(())
    }

    pub(crate) async fn submit_work(
        &mut self,
        request: w::WorkInput,
        schedule_turn: Option<&str>,
    ) -> Result<w::Receipt> {
        let mut tx = self.db.begin().await?;
        // A scheduled request starts its work once, however often its turn
        // asks.
        if let Some(turn) = schedule_turn {
            let started = sqlx::query(
                "UPDATE schedule_deliveries SET work_started=1 WHERE turn_id=? AND work_started=0",
            )
            .bind(turn)
            .execute(&mut *tx)
            .await?;
            if started.rows_affected() == 0 {
                return Err(conflict("this scheduled request already started its work"));
            }
        }
        if request.instruction.trim().is_empty() || request.instruction.len() > 12000 {
            return Err(invalid("invalid work instruction"));
        }
        let companion = self.companion(&request.companion_id).await?;
        let session_id = if request.session_id.is_empty() {
            id()
        } else {
            request.session_id
        };
        crate::configuration::identifier(&session_id)?;
        let mut session = if let Some(work) = self.work.get(&session_id) {
            // An unsaved stop has already canceled the runs in memory.
            work.session.clone()
        } else {
            store::get::<w::WorkSession>(&mut tx, "work", &session_id)
                .await?
                .unwrap_or_else(|| w::WorkSession {
                    id: session_id.clone(),
                    companion_id: companion.id.clone(),
                    ..Default::default()
                })
        };
        if session.companion_id != companion.id {
            return Err(denied("work belongs to another companion"));
        }
        let active = self
            .activations
            .get(companion.id.as_str())
            .map(|active| active.device_id.as_str());
        bind_device(&mut session, &request.device_id, active);
        if session
            .runs
            .iter()
            .filter(|run| run.outcome == w::Outcome::Unspecified)
            .count()
            >= 16
        {
            return Err(conflict("work queue is full"));
        }
        let run = w::Run {
            id: id(),
            instruction: request.instruction,
            outcome: w::Outcome::Unspecified.into(),
            ..Default::default()
        };
        let receipt = w::Receipt {
            id: run.id.clone(),
            session_id: session_id.clone(),
            ..Default::default()
        };
        session.runs.push(run);
        store::put(&mut tx, "work", &session_id, &session).await?;
        tx.commit().await?;
        let idle = match self.work.entry(session_id.clone()) {
            Entry::Occupied(mut entry) => {
                let work = entry.get_mut();
                work.session = session;
                work.active.is_none()
            }
            Entry::Vacant(entry) => {
                entry.insert(Work::new(session));
                true
            }
        };
        if idle {
            // The queue is durable. The next tick retries a failed start.
            let _queued = self.start_work(&session_id).await;
        }
        Ok(receipt)
    }

    async fn start_work(&mut self, session_id: &str) -> Result<()> {
        let work = self
            .work
            .get(session_id)
            .ok_or_else(|| missing("work session unavailable"))?;
        let mut session = work.session.clone();
        let Some(index) = session
            .runs
            .iter()
            .position(|run| run.outcome == w::Outcome::Unspecified)
        else {
            return Ok(());
        };
        let companion = self.companion(&session.companion_id).await?;
        let binding = self.selection(&companion, Role::Work).await;
        let run = &mut session.runs[index];
        run.outcome = w::Outcome::Running.into();
        run.started_at = now();
        let operation = Operation {
            companion: session.companion_id.clone(),
            run: run.id.clone(),
            brief: run.instruction.clone(),
            cancel: self.host.shutdown.child_token(),
        };
        let history = session.runs[index.saturating_sub(4)..index]
            .iter()
            .map(|run| {
                format!(
                    "Instruction: {}\nReport: {}",
                    truncate(&run.instruction, 1200),
                    truncate(&run.report, 1200)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        store::put(&mut *self.db.acquire().await?, "work", session_id, &session).await?;
        let work = self
            .work
            .get_mut(session_id)
            .context("work session missing")?;
        work.session = session;
        work.active = Some(Turn {
            id: operation.run.clone(),
            cancel: operation.cancel.clone(),
            partial_text: String::new(),
        });
        work.last_activity = Instant::now();
        work.warned = false;
        let host = self.host.clone();
        let models = self.models.clone();
        let session_id = session_id.to_owned();
        self.jobs.spawn(async move {
            let result = Arc::new(
                Box::pin(run_work(
                    &host,
                    &models,
                    &operation,
                    binding,
                    &history,
                    &session_id,
                ))
                .await,
            );
            loop {
                let session = session_id.clone();
                let run = operation.run.clone();
                let result = result.clone();
                if host
                    .call(move |actor| {
                        Box::pin(async move { actor.finish_work(&session, &run, &result).await })
                    })
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::select! {
                    () = operation.cancel.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
        Ok(())
    }

    async fn finish_work(
        &mut self,
        session_id: &str,
        run_id: &str,
        result: &Result<String>,
    ) -> Result<()> {
        let Some(work) = self.work.get_mut(session_id) else {
            return Ok(());
        };
        if !work
            .active
            .as_ref()
            .is_some_and(|active| active.id == run_id)
        {
            return Ok(());
        }
        let mut session = work.session.clone();
        let run = session
            .runs
            .iter_mut()
            .find(|run| run.id == run_id)
            .context("run missing")?;
        match result {
            Ok(report) => {
                run.outcome = w::Outcome::Completed.into();
                run.report.clone_from(report);
            }
            Err(failure) => {
                // Only the error chain reaches the log: tool failures carry
                // fixed text, provider failures only their status.
                tracing::warn!(
                    run = run_id,
                    error = format!("{failure:#}"),
                    "work run failed"
                );
                let error = failure.downcast_ref::<crate::error::ApiError>();
                run.outcome =
                    if error.is_some_and(|error| error.0 == connectrpc::ErrorCode::Unknown) {
                        w::Outcome::Unknown
                    } else {
                        w::Outcome::Failed
                    }
                    .into();
                run.report = error
                    .map_or_else(|| failure_report(failure), |error| error.1)
                    .into();
            }
        }
        let companion = session.companion_id.clone();
        // The outcome leads the report: a bare failure text such as "check the
        // external effect" reads as work still under way.
        let state = match run.outcome.as_known() {
            Some(w::Outcome::Completed) => "finished",
            Some(w::Outcome::Unknown) => "ended without knowing whether its last step took effect",
            _ => "failed and is no longer running",
        };
        let report = format!("[Work outcome] The work {state}. {}", run.report);
        let mut db = self.db.acquire().await?;
        store::put(&mut db, "work", session_id, &session).await?;
        work.active = None;
        work.session = session;
        if !work
            .session
            .runs
            .iter()
            .any(|run| run.outcome == w::Outcome::Unspecified)
        {
            self.work.remove(session_id);
        }
        drop(db);
        // The run is over: what a person allowed for it goes with it, and the
        // cards it left are answered no.
        let withdrawn = self.approvals.revoke(&companion, run_id);
        self.conversations.report(companion, report);
        if withdrawn != 0 {
            self.announce_snapshot().await?;
        }
        Ok(())
    }

    pub(crate) async fn stop_session(&mut self, session: &str, scope: Option<&str>) -> Result<()> {
        // Reporting success here would hide a wrong ID from the model.
        let Some(work) = self.work.get(session) else {
            return Err(missing(
                "no running work has this session ID; check it with list",
            ));
        };
        if scope.is_some_and(|scope| scope != work.session.companion_id) {
            return Err(denied("work belongs to another companion"));
        }
        halt_session(self, session).await
    }

    pub(crate) async fn tick_work(&mut self) {
        let queued: Vec<_> = self
            .work
            .iter()
            .filter(|(_, work)| {
                work.active.is_none()
                    && work
                        .session
                        .runs
                        .iter()
                        .any(|run| run.outcome == w::Outcome::Unspecified)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for session in queued {
            if self.start_work(&session).await.is_err() {
                tracing::warn!("queued work could not start");
            }
        }
        // A run waiting on the person has not stalled: the wait is theirs.
        let waiting: std::collections::HashSet<String> = self
            .approvals
            .pending
            .values()
            .map(|pending| pending.card.run_id.clone())
            .collect();
        let mut notices = Vec::new();
        for work in self.work.values_mut() {
            if work
                .active
                .as_ref()
                .is_some_and(|active| waiting.contains(&active.id))
            {
                work.last_activity = Instant::now();
                continue;
            }
            if work.active.is_some()
                && !work.warned
                && work.last_activity.elapsed() >= Duration::from_secs(120)
            {
                work.warned = true;
                notices.push((
                    work.session.companion_id.clone(),
                    format!(
                        "[Work status] Session {} has not reported progress for over 2 minutes.",
                        work.session.id
                    ),
                ));
            }
        }
        for (companion, message) in notices {
            self.notice(companion, message, "作業が2分以上進んでいません。".into());
        }
    }

    /// Marks a work run as active, which clears a pending stall warning.
    pub(crate) fn touch_work(&mut self, run: &str) -> bool {
        let Some(work) = self
            .work
            .values_mut()
            .find(|work| work.active.as_ref().is_some_and(|active| active.id == run))
        else {
            return false;
        };
        work.last_activity = Instant::now();
        work.warned = false;
        true
    }

    /// One run of `companion` that has not ended, as a test of the tools that
    /// act within a run sees it.
    #[cfg(test)]
    pub(crate) fn test_run(&mut self, companion: &str) -> Operation {
        let cancel = self.host.shutdown.child_token();
        let session = w::WorkSession {
            id: "session".into(),
            companion_id: companion.into(),
            ..Default::default()
        };
        self.work.insert(
            session.id.clone(),
            Work {
                active: Some(Turn {
                    id: "run".into(),
                    cancel: cancel.clone(),
                    partial_text: String::new(),
                }),
                ..Work::new(session)
            },
        );
        Operation {
            companion: companion.into(),
            run: "run".into(),
            brief: String::new(),
            cancel,
        }
    }
}

/// What the person reads when a run ends on a failure of its own rather than a
/// refusal: the cause where the turn names one, so they know what to change.
fn failure_report(failure: &anyhow::Error) -> &'static str {
    match failure.to_string().as_str() {
        crate::model::TOOL_CONTEXT_EXCEEDED | "input exceeds model context" => {
            "作業の途中経過が作業モデルの扱える長さを超えたため止めました。より長い文脈を扱えるモデルを作業に割り当てると続けられます。"
        }
        crate::model::TOOL_ROUND_LIMIT => {
            "操作の回数が1回の作業の上限に達したため止めました。途中までの操作は反映されている場合があります。"
        }
        crate::model::TOOL_CALL_AS_TEXT => {
            "作業モデルが操作の指示を正しい形式で出せなかったため止めました。別のモデルを作業に割り当てると改善する場合があります。"
        }
        _ => "作業を完了できませんでした。外部操作の結果を確認してください。",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_core::id::CompanionId;

    #[test]
    fn the_work_agent_reaches_memories_and_mind_read_only() -> Result<()> {
        let mut tools = crate::tools::Toolset::new();
        tools.push(crate::tools::memory_search()?);
        tools.push(crate::tools::mind_read()?);
        let names: Vec<String> = tools
            .definitions()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(names.contains(&"memory_search".to_owned()));
        assert!(names.contains(&"mind_read".to_owned()));
        Ok(())
    }

    #[test]
    fn a_session_binds_the_requested_or_active_device_only_once() {
        let mut session = w::WorkSession::default();
        bind_device(&mut session, "  ", Some("device-active"));
        assert_eq!(session.device_id, "device-active");

        let mut requested = w::WorkSession::default();
        bind_device(&mut requested, "device-asked", Some("device-active"));
        assert_eq!(requested.device_id, "device-asked");
        bind_device(&mut requested, "device-other", Some("device-active"));
        assert_eq!(requested.device_id, "device-asked");
    }

    #[tokio::test]
    async fn a_started_work_session_records_the_active_device() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                actor.activations.insert(
                    CompanionId::try_from("ene".to_owned())?,
                    w::Activation {
                        device_id: "device-7".into(),
                        companion_id: "ene".into(),
                        ..Default::default()
                    },
                );
                Ok(())
            })
        })
        .await?;
        let receipt = host
            .call(|actor| {
                Box::pin(async move {
                    actor
                        .submit_work(
                            w::WorkInput {
                                companion_id: "ene".into(),
                                instruction: "summarize the notes".into(),
                                ..Default::default()
                            },
                            None,
                        )
                        .await
                })
            })
            .await?;
        let session = host
            .call(move |actor| {
                Box::pin(async move {
                    let mut db = actor.db.acquire().await?;
                    store::get::<w::WorkSession>(&mut db, "work", &receipt.session_id).await
                })
            })
            .await?
            .context("work session missing")?;
        assert_eq!(session.device_id, "device-7");
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_start_and_completion_preserve_retryable_work() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                sqlx::raw_sql(
                    "CREATE TRIGGER fail_start BEFORE UPDATE ON records
                     WHEN OLD.kind='work' BEGIN SELECT RAISE(FAIL, 'write failed'); END",
                )
                .execute(&actor.db)
                .await?;
                let request = w::WorkInput {
                    session_id: "retry".into(),
                    companion_id: "ene".into(),
                    instruction: "check a fixture".into(),
                    ..Default::default()
                };
                let accepted = actor.submit_work(request, None).await?;
                assert!(actor.work["retry"].active.is_none());
                assert_eq!(
                    actor.work["retry"].session.runs[0].outcome,
                    w::Outcome::Unspecified
                );
                sqlx::raw_sql("DROP TRIGGER fail_start")
                    .execute(&actor.db)
                    .await?;
                actor.tick_work().await;
                assert_eq!(
                    actor.work["retry"].session.runs[0].outcome,
                    w::Outcome::Running
                );
                sqlx::raw_sql(
                    "CREATE TRIGGER fail_finish BEFORE UPDATE ON records
                     WHEN OLD.kind='work' BEGIN SELECT RAISE(FAIL, 'write failed'); END",
                )
                .execute(&actor.db)
                .await?;
                let result = Ok("done".into());
                assert!(
                    actor
                        .finish_work("retry", &accepted.id, &result)
                        .await
                        .is_err()
                );
                assert!(actor.work["retry"].active.is_some());
                assert_eq!(
                    actor.work["retry"].session.runs[0].outcome,
                    w::Outcome::Running
                );
                sqlx::raw_sql("DROP TRIGGER fail_finish")
                    .execute(&actor.db)
                    .await?;
                actor.finish_work("retry", &accepted.id, &result).await?;
                let stored: w::WorkSession =
                    store::get(&mut *actor.db.acquire().await?, "work", "retry")
                        .await?
                        .context("work missing")?;
                assert_eq!(stored.runs.len(), 1);
                assert_eq!(stored.runs[0].outcome, w::Outcome::Completed);
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// Gives a session one active run, with what a person allowed for it and a
    /// card it left waiting.
    fn current_run(actor: &mut Actor, session: &mut w::WorkSession) {
        let cancel = actor.host.shutdown.child_token();
        actor.work.insert(
            session.id.clone(),
            Work {
                active: Some(Turn {
                    id: "run".into(),
                    cancel,
                    partial_text: String::new(),
                }),
                ..Work::new(session.clone())
            },
        );
        actor.approvals.for_run.push(ene_core::policy::RunGrant {
            companion: "ene".into(),
            run: "run".into(),
            receiver: "workspace/local".into(),
            operation: "work.write".into(),
            device: String::new(),
            revision: actor.approvals.revision,
        });
        let (response, _answered) = tokio::sync::oneshot::channel();
        actor.approvals.pending.insert(
            "card".into(),
            crate::approval::Pending {
                card: w::Approval {
                    id: "card".into(),
                    companion_id: "ene".into(),
                    run_id: "run".into(),
                    ..Default::default()
                },
                response,
            },
        );
    }

    #[tokio::test]
    async fn a_finished_run_takes_its_run_grant_and_its_cards_with_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let mut session = w::WorkSession {
                    id: "session".into(),
                    companion_id: "ene".into(),
                    runs: vec![w::Run {
                        id: "run".into(),
                        outcome: w::Outcome::Running.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                current_run(actor, &mut session);
                actor
                    .finish_work("session", "run", &Ok("done".into()))
                    .await?;
                assert!(
                    actor.approvals.for_run.is_empty(),
                    "the run's grant ends with it"
                );
                assert!(
                    actor.approvals.pending.is_empty(),
                    "a card for a finished run is answered no"
                );
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_halted_session_takes_its_run_grant_and_its_cards_with_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let mut session = w::WorkSession {
                    id: "session".into(),
                    companion_id: "ene".into(),
                    runs: vec![w::Run {
                        id: "run".into(),
                        outcome: w::Outcome::Running.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                current_run(actor, &mut session);
                actor.stop_session("session", None).await?;
                assert!(
                    actor.approvals.for_run.is_empty(),
                    "an interrupted run grants nothing"
                );
                assert!(actor.approvals.pending.is_empty());
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_stop_cancels_immediately_and_can_be_retried() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let session = w::WorkSession {
                    id: "session".into(),
                    companion_id: "ene".into(),
                    runs: vec![
                        w::Run {
                            id: "active".into(),
                            outcome: w::Outcome::Running.into(),
                            ..Default::default()
                        },
                        w::Run {
                            id: "queued".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                };
                let mut db = actor.db.acquire().await?;
                store::put(&mut db, "work", &session.id, &session).await?;
                drop(db);
                let cancel = actor.host.shutdown.child_token();
                actor.work.insert(
                    session.id.clone(),
                    Work {
                        active: Some(Turn {
                            id: "active".into(),
                            cancel: cancel.clone(),
                            partial_text: String::new(),
                        }),
                        ..Work::new(session)
                    },
                );
                sqlx::query(
                    "CREATE TRIGGER fail_stop BEFORE UPDATE ON records WHEN OLD.kind='work'
                 BEGIN SELECT RAISE(FAIL, 'stop write failed'); END",
                )
                .execute(&actor.db)
                .await?;
                assert!(actor.stop_session("session", None).await.is_err());
                assert!(cancel.is_cancelled());
                assert!(actor.work["session"].active.is_none());
                assert!(
                    actor.work["session"]
                        .session
                        .runs
                        .iter()
                        .all(|run| run.outcome == w::Outcome::Stopped)
                );

                sqlx::query("DROP TRIGGER fail_stop")
                    .execute(&actor.db)
                    .await?;
                actor.stop_session("session", None).await?;
                assert!(!actor.work.contains_key("session"));
                // A finished or unknown session is an error, so a wrong ID is visible.
                assert!(actor.stop_session("session", None).await.is_err());
                assert!(actor.stop_session("unknown", None).await.is_err());
                let mut db = actor.db.acquire().await?;
                let saved: w::WorkSession = store::get(&mut db, "work", "session")
                    .await?
                    .context("work session missing")?;
                assert!(
                    saved
                        .runs
                        .iter()
                        .all(|run| run.outcome == w::Outcome::Stopped)
                );
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[test]
    fn a_run_that_outgrew_its_context_says_so() {
        let context = anyhow::anyhow!(crate::model::TOOL_CONTEXT_EXCEEDED);
        assert!(failure_report(&context).contains("長さを超えた"));
        let rounds = anyhow::anyhow!(crate::model::TOOL_ROUND_LIMIT);
        assert!(failure_report(&rounds).contains("上限"));
        let as_text = anyhow::anyhow!(crate::model::TOOL_CALL_AS_TEXT);
        assert!(failure_report(&as_text).contains("正しい形式で出せなかった"));
        let other = anyhow::anyhow!("socket closed");
        assert!(failure_report(&other).contains("外部操作の結果を確認"));
    }
}
