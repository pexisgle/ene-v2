//! What a work run leaves behind: a report the companion answers, and a run the
//! last host cut off.
//!
//! A run reports once, to the turn that answers it. The report waits in the
//! companion's inbox until a turn takes it, and a run nothing reported is settled
//! as the next host starts.

use crate::{
    inbox,
    testing::{Reply, Scripted, TestActor, TestHost, column, waiting},
    work::runs,
};
use anyhow::Result;
use ene_core::event::{Ending, Event};
use ene_rpc::{self as w, model_selection::Role};

/// The ids of the reports that wait.
const WAITING: &str = "SELECT id FROM inbox";

/// The person speaks while the companion is about to tell them of a report. The
/// report waits for another turn, which is the same turn again.
#[tokio::test]
async fn a_report_whose_turn_was_interrupted_is_told_again() -> Result<()> {
    let models = Scripted::start().await?;
    models.answer(
        Role::Dialogue,
        [Reply::hold(), Reply::say("調べています。")],
    );
    let mut host = TestHost::with(&models, &[Role::Dialogue]).await?;
    let report = host
        .call(async |actor| {
            let ended = Event::WorkEnded {
                ending: Ending::Finished,
                report: "the notes are summarized".into(),
            };
            let report = waiting(actor, "run-1", ended).await?;
            inbox::deliver(actor).await?;
            Ok(report)
        })
        .await?;
    models.until_asked(Role::Dialogue, 1).await?;
    let own = host.say("what are you doing?").await?;
    for (turn, outcome) in [
        (&report, w::Outcome::Stopped),
        (&own, w::Outcome::Completed),
    ] {
        let ended = host.watch().await?.turn;
        assert_eq!((&ended.turn_id, ended.outcome), (turn, outcome.into()));
    }
    let kept = host.call(async |actor| column::<String>(&actor.db, WAITING).await);
    assert_eq!(kept.await?, [report.as_str()], "nothing answered it yet");
    host.retry_waiting().await?;
    let answered = host.watch().await?.turn;
    assert_eq!(answered.turn_id, report);
    assert_eq!(answered.outcome, w::Outcome::Completed);
    let left = host.call(async |actor| column::<String>(&actor.db, WAITING).await);
    assert!(left.await?.is_empty(), "the turn that answered it took it");
    Ok(())
}

#[tokio::test]
async fn a_run_cut_off_by_a_restart_is_reported_once() -> Result<()> {
    let actor = TestActor::new().await?;
    let mut db = actor.db.acquire().await?;
    runs::add_session(&mut db, "session", "ene").await?;
    let run = runs::add_run(&mut db, "session", "check the notes").await?;
    runs::start(&mut db, &run, 1).await?;
    drop(db);
    let actor = actor.restart().await?;
    let reported = "SELECT source FROM inbox WHERE event->>'$.kind'='work_ended'";
    assert_eq!(column::<String>(&actor.db, reported).await?, [run]);
    let kept = runs::all(&mut *actor.db.acquire().await?).await?;
    assert_eq!(kept[0].state, w::WorkState::Unknown);
    assert_eq!(kept[0].report, runs::CUT_OFF_REPORT);
    // A second start finds the run settled and says nothing again.
    let actor = actor.restart().await?;
    assert_eq!(column::<String>(&actor.db, WAITING).await?.len(), 1);
    Ok(())
}
