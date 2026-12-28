//! What a schedule does: when it fires, what it leaves waiting, and what a
//! restart keeps of it.
//!
//! A due schedule becomes an entry in the companion's inbox, and the entry is the
//! turn that answers it. A turn that could not be answered leaves its entry for
//! another attempt, so the person hears of it once and never twice.

use crate::{
    actor::now,
    inbox,
    schedule::{queue_due, schedule_tool},
    testing::{TestActor, TestHost, column, refusal, turn, waiting},
};
use anyhow::Result;
use ene_core::event::{Ending, Event};
use ene_rpc::{self as w, ErrorReason};

/// The ids of the entries that wait in the inbox.
const WAITING: &str = "SELECT id FROM inbox ORDER BY position";

/// How many schedules are left.
const SCHEDULES: &str = "SELECT count(*) FROM schedules";

/// How often each entry was delivered.
const ATTEMPTS: &str = "SELECT attempts FROM inbox ORDER BY position";

#[tokio::test]
async fn a_schedule_survives_a_restart_and_keeps_waiting_for_an_answer() -> Result<()> {
    let mut host = TestHost::new().await?;
    let queued = host
        .call(async |actor| {
            sqlx::query("INSERT INTO schedules VALUES('reminder','ene','remind me',NULL,'UTC',1)")
                .execute(&actor.db)
                .await?;
            queue_due(&actor.db).await?;
            inbox::deliver(actor).await?;
            column::<String>(&actor.db, WAITING).await
        })
        .await?;
    // There is no dialogue model, so the turn ends at once and its entry waits.
    let failed = host.watch().await?.turn;
    assert_eq!(failed.outcome, w::Outcome::Failed);
    assert_eq!(queued, [failed.turn_id]);

    let host = host.restart().await?;
    host.call(async move |actor| {
        assert_eq!(column::<String>(&actor.db, WAITING).await?, queued);
        assert_eq!(
            column::<i64>(&actor.db, SCHEDULES).await?,
            [0],
            "it was due once"
        );
        Ok(())
    })
    .await?;
    assert!(host.journal().await?.is_empty(), "nothing was answered");
    Ok(())
}

#[tokio::test]
async fn busy_companions_do_not_fill_the_delivery_batch() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    turn(actor, "busy", "dialogue");
    for index in 0..33 {
        let companion = if index < 32 { "busy" } else { "ene" };
        sqlx::query(
            "INSERT INTO inbox(id,companion_id,source,event,ready_at)
             VALUES(?1,?2,'schedule',json_object('kind','schedule_due','instruction','remind me'),?1)",
        )
        .bind(index)
        .bind(companion)
        .execute(&actor.db)
        .await?;
    }
    inbox::deliver(actor).await?;
    let attempted = "SELECT companion_id FROM inbox WHERE attempts > 0";
    assert_eq!(column::<String>(&actor.db, attempted).await?, ["ene"]);
    Ok(())
}

/// A host that slept through many times of a schedule fires it once, and waits
/// for the next one from now.
#[tokio::test]
async fn an_overdue_cron_fires_once() -> Result<()> {
    let actor = TestActor::new().await?;
    sqlx::query("INSERT INTO schedules VALUES('cron','ene','tick','* * * * *','UTC',?)")
        .bind(now() - 7200)
        .execute(&actor.db)
        .await?;
    queue_due(&actor.db).await?;
    assert_eq!(column::<String>(&actor.db, WAITING).await?.len(), 1);
    let due = column::<i64>(&actor.db, "SELECT due FROM schedules").await?;
    assert!(due[0] > now() - 5, "it catches up on what it missed");
    Ok(())
}

#[tokio::test]
async fn a_schedule_that_cannot_be_queued_holds_back_no_report() -> Result<()> {
    let mut actor = TestActor::new().await?;
    sqlx::query("INSERT INTO schedules VALUES('broken','ene','tick','not a cron','UTC',1)")
        .execute(&actor.db)
        .await?;
    let report = Event::WorkEnded {
        ending: Ending::Finished,
        report: "done".into(),
    };
    waiting(&actor, "run-1", report).await?;
    actor.tick().await;
    assert_eq!(column::<i64>(&actor.db, ATTEMPTS).await?, [1]);
    Ok(())
}

#[tokio::test]
async fn a_cron_with_no_date_left_fires_a_last_time_and_goes() -> Result<()> {
    let actor = TestActor::new().await?;
    sqlx::query(
        "INSERT INTO schedules VALUES
             ('over','ene','the last one','0 0 9 1 1 * 2025','UTC',1),
             ('other','ene','water the plants',NULL,'UTC',2)",
    )
    .execute(&actor.db)
    .await?;
    queue_due(&actor.db).await?;
    let sources = "SELECT source FROM inbox ORDER BY position";
    let queued = column::<String>(&actor.db, sources).await?;
    assert_eq!(queued, ["over", "other"]);
    assert_eq!(column::<i64>(&actor.db, SCHEDULES).await?, [0]);
    Ok(())
}

/// The once-only schedule already left its instruction to its entry, and another
/// companion's entry names the same source.
#[tokio::test]
async fn deleting_a_schedule_removes_only_its_own_waiting_entry() -> Result<()> {
    let actor = TestActor::new().await?;
    let due = Event::ScheduleDue {
        instruction: "water the plants".into(),
    };
    for companion in ["ene", "other"] {
        inbox::push(&mut *actor.db.acquire().await?, companion, "gone", &due).await?;
    }
    sqlx::query("INSERT INTO schedules VALUES('cron','ene','tick','* * * * *','UTC',1)")
        .execute(&actor.db)
        .await?;
    for id in ["gone", "cron"] {
        let call = serde_json::json!({"action": "delete", "id": id});
        let answered = schedule_tool(&actor, "ene", serde_json::from_value(call)?).await?;
        assert_eq!(answered, "Schedule removed.");
    }
    let owners = "SELECT companion_id FROM inbox";
    assert_eq!(column::<String>(&actor.db, owners).await?, ["other"]);
    assert_eq!(column::<i64>(&actor.db, SCHEDULES).await?, [0]);
    Ok(())
}

/// The entry that asked for the work is taken as it starts, so a turn that is
/// attempted again starts nothing.
#[tokio::test]
async fn a_scheduled_turn_starts_its_work_once() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let instruction = "summarize the notes";
    let due = Event::ScheduleDue {
        instruction: instruction.into(),
    };
    let turn = waiting(actor, "evening", due).await?;
    actor
        .submit_work("ene", "", instruction.into(), Some(&turn))
        .await?;
    let entries = "SELECT count(*) FROM inbox";
    assert_eq!(column::<i64>(&actor.db, entries).await?, [0]);
    let again = actor
        .submit_work("ene", "", instruction.into(), Some(&turn))
        .await;
    assert_eq!(
        refusal(again),
        "this scheduled request already started its work"
    );
    Ok(())
}

#[tokio::test]
async fn a_repeated_attempt_does_not_tell_the_person_again() -> Result<()> {
    let mut host = TestHost::new().await?;
    host.call(async |actor| {
        let ended = Event::WorkEnded {
            ending: Ending::Failed,
            report: "the model stopped".into(),
        };
        waiting(actor, "run-1", ended).await
    })
    .await?;
    for told in [Some(ErrorReason::ModelUnassigned), None] {
        host.retry_waiting().await?;
        let turn = host.watch().await?.turn;
        assert_eq!(turn.outcome, w::Outcome::Failed);
        let reason = turn.failure.as_option().and_then(|failure| failure.reason);
        assert_eq!(reason.and_then(|reason| reason.as_known()), told);
    }
    let attempts = host.call(async |actor| column::<i64>(&actor.db, ATTEMPTS).await);
    assert_eq!(attempts.await?, [2], "the entry waits for another try");
    Ok(())
}
