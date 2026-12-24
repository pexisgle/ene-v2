//! What a companion owns, and what it keeps when it is deleted or moves.
//!
//! Everything a companion wrote, remembered or was given belongs to it alone,
//! except the memory it shared. These tests read what a deletion takes with it,
//! and what one companion's move leaves of another's.

use crate::{
    device::perception::Watches,
    store,
    testing::{TestActor, activate, add_companion, column, connect},
    work::runs,
};
use anyhow::Result;
use ene_rpc as w;

#[tokio::test]
async fn a_companion_that_moves_leaves_the_others_where_they_are() -> Result<()> {
    let mut actor = TestActor::new().await?;
    add_companion(&mut actor, "mika").await?;
    for device in ["one", "two"] {
        connect(&mut actor, device, vec![]).await?;
    }
    for (companion, device) in [("ene", "one"), ("mika", "two"), ("ene", "two")] {
        activate(&mut actor, companion, device).await?;
    }
    assert_eq!(actor.on_device("one").count(), 0);
    assert_eq!(actor.on_device("two").collect::<Vec<_>>(), ["ene", "mika"]);
    let places = actor.restart().await?.snapshot().await?.activations;
    let places = places.iter().map(|place| place.device_id.as_str());
    assert!(places.eq(["two", "two"]), "a restart moved somebody");
    Ok(())
}

/// Everything a deleted companion owned goes with it, and the fact it shared
/// stays for whoever kept it.
#[tokio::test]
async fn deleting_a_companion_removes_only_what_it_owned() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    add_companion(actor, "mika").await?;
    for companion in ["ene", "mika"] {
        for statement in [
            "INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,message_id)
             VALUES(?1,1,'m-' || ?1,'t','user','hello',0,?1 || '-m')",
            "INSERT INTO conversation_summaries VALUES(?1,1,'summary')",
            "INSERT INTO conversation_injections VALUES(?1,'t','memory',1)",
            "INSERT INTO memories(id,companion_id,shared,revision,text,importance,provenance,updated_at,last_used)
             VALUES(?1 || '-own',?1,0,1,'own',5,'{}',0,0),(?1 || '-shared',?1,1,1,'shared',5,'{}',0,0)",
            "INSERT INTO skills VALUES(?1,'skill','overview','steps')",
            "INSERT INTO schedules VALUES(?1 || '-schedule',?1,'instruction',NULL,'UTC',1)",
            "INSERT INTO inbox(id,companion_id,source,event,ready_at)
             VALUES(?1 || '-turn',?1,?1,json_object('kind','schedule_due','instruction','x'),1)",
        ] {
            sqlx::query(statement)
                .bind(companion)
                .execute(&actor.db)
                .await?;
        }
        let mut db = actor.db.acquire().await?;
        store::put(&mut db, companion, &w::Mind::default()).await?;
        store::put(&mut db, companion, &Watches::default()).await?;
        let session = format!("{companion}-work");
        runs::add_session(&mut db, &session, companion).await?;
        let run = runs::add_run(&mut db, &session, "work").await?;
        runs::end(&mut db, &run, runs::State::Completed, "done").await?;
    }
    let reflection = actor.host.shutdown.child_token();
    let reflecting = &mut actor.conversations.reflecting;
    reflecting.insert("mika".into(), reflection.clone().drop_guard());
    let mika = w::Id {
        id: "mika".into(),
        ..Default::default()
    };
    actor.delete_companion(mika).await?;
    assert!(actor.conversations.reflecting.is_empty());
    assert!(reflection.is_cancelled(), "its reflection goes on");
    // Ene keeps all of its rows; Mika's own go, and the fact it shared stays.
    for (left, count) in [
        ("SELECT count(*) FROM conversation_messages", 1),
        ("SELECT count(*) FROM conversation_summaries", 1),
        ("SELECT count(*) FROM conversation_injections", 1),
        ("SELECT count(*) FROM memories WHERE shared=0", 1),
        ("SELECT count(*) FROM memories WHERE shared=1", 2),
        ("SELECT count(*) FROM skills", 1),
        ("SELECT count(*) FROM schedules", 1),
        ("SELECT count(*) FROM inbox", 1),
        ("SELECT count(*) FROM work_sessions", 1),
        ("SELECT count(*) FROM work_runs", 1),
    ] {
        assert_eq!(column::<i64>(&actor.db, left).await?, [count], "{left}");
    }
    let mut db = actor.db.acquire().await?;
    assert_eq!(store::ids::<w::Mind>(&mut db).await?, ["ene"]);
    assert_eq!(store::ids::<Watches>(&mut db).await?, ["ene"]);
    Ok(())
}
