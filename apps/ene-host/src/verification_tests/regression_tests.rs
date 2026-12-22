use super::*;
use crate::actor::now;
use crate::testing::{TestActor, TestHost};
use ene_core::{
    event::{Ending, Event},
    mind::{Message, Role},
};

#[tokio::test]
async fn schedule_survives_restart_and_recognizes_a_durable_reply() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = crate::store::open(root.path()).await?;
    sqlx::query("INSERT INTO schedules VALUES('reminder','ene','remind me',NULL,'UTC',?)")
        .bind(now() - 1)
        .execute(&store)
        .await?;
    store.close().await;

    let (host, running) = start(root.path()).await?;
    let turn = host
        .call(|actor| {
            Box::pin(async move {
                crate::schedule::queue_due(&actor.db).await?;
                crate::inbox::deliver(actor).await?;
                assert!(
                    actor.conversations.turns.is_empty(),
                    "there is no dialogue model"
                );
                let turn = sqlx::query_scalar::<_, String>("SELECT id FROM inbox")
                    .fetch_one(&actor.db)
                    .await?;
                Ok(turn)
            })
        })
        .await?;
    stop(&host, running).await?;

    let (host, running) = start(root.path()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            let stored = sqlx::query_scalar::<_, String>("SELECT id FROM inbox")
                .fetch_one(&actor.db)
                .await?;
            assert_eq!(stored, turn);
            actor
                .append_message(
                    "ene",
                    Message {
                        id: "completed-message".into(),
                        turn_id: turn,
                        role: Role::Assistant,
                        text: "Scheduled reminder".into(),
                        time: now(),
                    },
                    None,
                )
                .await?;
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;

    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            sqlx::query("UPDATE inbox SET ready_at=0")
                .execute(&actor.db)
                .await?;
            crate::inbox::deliver(actor).await?;
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM schedules")
                    .fetch_one(&actor.db)
                    .await?,
                0
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM inbox")
                    .fetch_one(&actor.db)
                    .await?,
                0,
                "the reply that was already journalled answers it"
            );
            assert_eq!(actor.journal("ene").await?.len(), 1);
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn changing_one_companions_device_leaves_the_other_subscription_live() -> Result<()> {
    let (root, host, running) = boot().await?;
    host.call(|actor| {
        Box::pin(async move {
            let mut other = actor.companion("ene").await?;
            other.id = "other".into();
            other.revision = 0;
            actor.put_companion(other).await?;
            for device in ["one", "two"] {
                crate::device::connect(actor, device, vec![]).await?;
            }
            let first = crate::device::activate(actor, activation("ene", "one")).await?;
            let other = crate::device::activate(actor, activation("other", "two")).await?;
            let changed = crate::device::activate(actor, activation("ene", "two")).await?;
            assert!(crate::device::active(actor, "one", first.generation).is_err());
            assert_eq!(
                crate::device::active(actor, "two", other.generation)?.companion_id,
                "other"
            );
            assert_eq!(
                crate::device::active(actor, "two", changed.generation)?.companion_id,
                "ene"
            );
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
    let (host, running) = start(root.path()).await?;
    let snapshot = host.call(|actor| Box::pin(actor.snapshot())).await?;
    assert_eq!(snapshot.activations.len(), 2);
    assert!(
        snapshot
            .activations
            .iter()
            .all(|entry| entry.device_id == "two")
    );
    stop(&host, running).await?;
    Ok(())
}

fn activation(companion: &str, device: &str) -> w::ActivationRequest {
    w::ActivationRequest {
        companion_id: companion.into(),
        device_id: device.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn model_role_fallback_resolves_secondary_roles_from_dialogue_and_work() -> Result<()> {
    let (_root, host, running) = boot().await?;
    host.call(|actor| {
        Box::pin(async move {
            let companion = seed_models(
                actor,
                "http://127.0.0.1:9999/v1".into(),
                &[w::model_selection::Role::Dialogue],
                None,
            )
            .await?;
            for role in [
                w::model_selection::Role::Work,
                w::model_selection::Role::Reflection,
                w::model_selection::Role::Perception,
                w::model_selection::Role::Policy,
            ] {
                let (sel, _) = actor.selection(&companion, role).await?;
                assert_eq!(sel.model, "fixture");
            }
            let mut companion = companion;
            companion.models.push(w::ModelSelection {
                role: w::model_selection::Role::Work.into(),
                connection_id: companion.models[0].connection_id.clone(),
                model: "work-model".into(),
                ..Default::default()
            });
            let companion = actor.put_companion(companion).await?;
            let (policy_sel, _) = actor
                .selection(&companion, w::model_selection::Role::Policy)
                .await?;
            assert_eq!(policy_sel.model, "work-model");
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn superseded_memory_is_excluded_from_search_and_recall() -> Result<()> {
    let (_root, host, running) = boot().await?;
    let (old, updated) = host
        .call(|actor| {
            Box::pin(async move {
                let old = crate::memory::change_memory(actor, remember("旧好物はメロンソーダ", 5))
                    .await?;
                let old = applied_memory(old);
                let updated = crate::memory::change_memory(
                    actor,
                    w::MemoryChange {
                        operation: w::memory_change::Operation::Correct.into(),
                        memory: Some(w::Memory {
                            id: old.id.clone(),
                            companion_id: "ene".into(),
                            text: "新しい好物は苺ミルク".into(),
                            importance: 5,
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?;
                let updated = applied_memory(updated);
                let recalled = crate::memory::recall(actor, "ene", "メロンソーダ").await?;
                assert!(
                    recalled.iter().all(|item| item.id != old.id),
                    "auto recall must exclude superseded memories"
                );
                Ok((old, updated))
            })
        })
        .await?;
    let old_hits = search(&host, "メロンソーダ").await?;
    assert_eq!(
        old_hits.items.len(),
        1,
        "explicit search must still surface superseded memories"
    );
    assert_eq!(old_hits.items[0].id, old.id);
    assert_eq!(old_hits.items[0].superseded_by, updated.id);
    let new_hits = search(&host, "苺ミルクは好き？").await?;
    assert_eq!(new_hits.items.len(), 1);
    assert_eq!(new_hits.items[0].id, updated.id);
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn busy_companions_do_not_fill_the_delivery_batch() -> Result<()> {
    let (_root, host, running) = boot().await?;
    host.call(|actor| Box::pin(async {
        actor.conversations.turns.insert("busy".into(), crate::actor::Turn {
            id: "dialogue".into(),
            cancel: actor.host.shutdown.child_token(),
            partial_text: String::new(),
        });
        for index in 0..33 {
            let companion = if index < 32 { "busy" } else { "ene" };
            sqlx::query(
                "INSERT INTO inbox(id,companion_id,source,event,ready_at)
                 VALUES(?,?,'schedule',json_object('kind','schedule_due','instruction','remind me'),?)",
            )
            .bind(format!("turn-{index}")).bind(companion).bind(index).execute(&actor.db).await?;
        }
        crate::inbox::deliver(actor).await?;
        let attempted: Vec<String> = sqlx::query_scalar(
            "SELECT companion_id FROM inbox WHERE attempts > 0",
        ).fetch_all(&actor.db).await?;
        assert_eq!(attempted, ["ene"]);
        Ok(())
    })).await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn overdue_cron_schedule_advances_from_now_without_catchup_storm() -> Result<()> {
    let (_root, host, running) = boot().await?;
    host.call(|actor| {
        Box::pin(async move {
            let two_hours_ago = now() - 7200;
            sqlx::query("INSERT INTO schedules VALUES('cron-1','ene','tick','* * * * *','UTC',?)")
                .bind(two_hours_ago)
                .execute(&actor.db)
                .await?;
            crate::schedule::queue_due(&actor.db).await?;
            let next_due =
                sqlx::query_scalar::<_, i64>("SELECT due FROM schedules WHERE id='cron-1'")
                    .fetch_one(&actor.db)
                    .await?;
            assert!(
                next_due > now() - 5,
                "overdue cron must jump to next future tick instead of catching up past ticks"
            );
            Ok(())
        })
    })
    .await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn reconnect_snapshots_the_active_reply_before_resuming_live_deltas() -> Result<()> {
    let (_root, host, running) = boot().await?;
    host.call(|actor| Box::pin(async {
        let (_, mut first) = actor.subscribe().await?;
        actor.conversations.turns.insert("ene".into(), crate::actor::Turn {
            id: "reply".into(), cancel: actor.host.shutdown.child_token(), partial_text: String::new(),
        });
        let delta = |turn_id: &str, text: &str, reset| w::TextDelta {
            companion_id: "ene".into(), turn_id: turn_id.into(), text: text.into(), reset, ..Default::default()
        };
        actor.emit_delta(delta("reply", "first", false));
        assert!(matches!(first.try_recv()?.payload, Some(Payload::Delta(delta)) if delta.text == "first"));
        drop(first);
        actor.emit_delta(delta("reply", " ignored reset text", true));
        actor.emit_delta(delta("old", "ignored stale reply", false));
        actor.emit_delta(delta("reply", "while offline", false));

        let (event, mut reconnected) = actor.subscribe().await?;
        let Some(Payload::Snapshot(snapshot)) = &event.payload else { anyhow::bail!("expected an initial snapshot") };
        assert_eq!(snapshot.active_turns, [w::ActiveTurn {
            companion_id: "ene".into(), turn_id: "reply".into(), partial_text: "while offline".into(), ..Default::default()
        }]);
        actor.emit_delta(delta("reply", " after reconnect", false));
        let update = reconnected.try_recv()?;
        assert!(matches!(update.payload, Some(Payload::Delta(delta)) if delta.turn_id == "reply" && delta.text == " after reconnect"));
        actor.cancel_turn("ene").await;
        assert_eq!(actor.snapshot().await?.active_turns, []);
        Ok(())
    })).await?;
    stop(&host, running).await?;
    Ok(())
}

#[tokio::test]
async fn mcp_stdio_without_a_secret_variable_refuses_a_credential() -> Result<()> {
    let (_root, host, running) = boot().await?;
    let stdio_no_var = host
        .call(|actor| {
            Box::pin(async move {
                actor
                    .put_connection(w::Connection {
                        id: "stdio-no-var".into(),
                        name: "Stdio No Var".into(),
                        kind: w::ProviderKind::McpStdio.into(),
                        command: "echo".into(),
                        enabled: true,
                        ..Default::default()
                    })
                    .await
            })
        })
        .await?;
    let err = crate::configuration::credential::put(
        host.clone(),
        w::ConnectionChange {
            connection: stdio_no_var.into(),
            secret: Some("secret".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(
        err.is_err(),
        "McpStdio without secret_env_var must reject credential"
    );
    stop(&host, running).await?;
    Ok(())
}

/// A host whose dialogue model answers at once, and the fixture it answers to.
async fn answering_host() -> Result<(TestHost, tokio::task::JoinHandle<std::io::Result<()>>)> {
    let body = std::sync::Arc::new(std::sync::Mutex::new(serde_json::Value::Null));
    let (server, base) = serve(streamed_reply_router(body)).await?;
    let host = TestHost::new().await?;
    host.call(move |actor| {
        Box::pin(async move {
            seed_models(
                actor,
                format!("{base}/v1"),
                &[w::model_selection::Role::Dialogue],
                None,
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await?;
    Ok((host, server))
}

/// Waits for a turn to complete, `turn` itself when it is named.
async fn wait_for_turn(
    events: &mut tokio::sync::broadcast::Receiver<w::Event>,
    turn: Option<&str>,
) -> Result<w::TurnState> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(Payload::Turn(state)) = events.recv().await?.payload
                && state.outcome == w::Outcome::Completed
                && turn.is_none_or(|turn| state.turn_id == turn)
            {
                return Ok::<_, anyhow::Error>(*state);
            }
        }
    })
    .await?
}

/// Every notice published since the last look.
fn notices(events: &mut tokio::sync::broadcast::Receiver<w::Event>) -> Vec<String> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event.payload {
            Some(Payload::Notice(notice)) => Some(notice.text),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_interrupted_work_report_is_delivered_again_until_a_turn_answers_it() -> Result<()> {
    let (mut host, server) = answering_host().await?;
    let turn = host
        .call(|actor| {
            Box::pin(async move {
                crate::inbox::push(
                    &mut *actor.db.acquire().await?,
                    "ene",
                    "run-1",
                    &Event::WorkEnded {
                        ending: Ending::Finished,
                        report: "the notes are summarized".into(),
                    },
                )
                .await?;
                let turn: String = sqlx::query_scalar("SELECT id FROM inbox")
                    .fetch_one(&actor.db)
                    .await?;
                crate::inbox::deliver(actor).await?;
                assert!(
                    actor.conversations.turns.contains_key("ene"),
                    "the report starts the turn that answers it"
                );
                // The person speaks before that turn can end, which cancels it.
                actor
                    .send(w::SendRequest {
                        companion_id: "ene".into(),
                        text: "what are you doing?".into(),
                        ..Default::default()
                    })
                    .await?;
                let waiting: Vec<(String, i64)> = sqlx::query_as("SELECT id, attempts FROM inbox")
                    .fetch_all(&actor.db)
                    .await?;
                assert_eq!(
                    waiting,
                    [(turn.clone(), 1)],
                    "the interrupted turn leaves its entry for another try"
                );
                Ok::<_, anyhow::Error>(turn)
            })
        })
        .await?;
    // The person's own turn ends, answering nothing in the inbox.
    wait_for_turn(&mut host.events, None).await?;
    host.call(|actor| {
        Box::pin(async move {
            sqlx::query("UPDATE inbox SET ready_at=0")
                .execute(&actor.db)
                .await?;
            crate::inbox::deliver(actor).await?;
            Ok::<_, anyhow::Error>(())
        })
    })
    .await?;
    let answered = wait_for_turn(&mut host.events, Some(&turn)).await?;
    assert_eq!(answered.turn_id, turn, "the entry is its turn's id again");
    let left: i64 = host
        .call(|actor| {
            Box::pin(async move {
                Ok::<_, anyhow::Error>(
                    sqlx::query_scalar("SELECT count(*) FROM inbox")
                        .fetch_one(&actor.db)
                        .await?,
                )
            })
        })
        .await?;
    assert_eq!(left, 0, "the turn that answered it takes it away");
    server.abort();
    host.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_schedule_that_cannot_be_queued_holds_back_no_report() -> Result<()> {
    let mut actor = TestActor::new().await?;
    sqlx::query("INSERT INTO schedules VALUES('broken','ene','tick','not a cron','UTC',1)")
        .execute(&actor.db)
        .await?;
    crate::inbox::push(
        &mut *actor.db.acquire().await?,
        "ene",
        "run-1",
        &Event::WorkEnded {
            ending: Ending::Finished,
            report: "done".into(),
        },
    )
    .await?;
    actor.tick().await;
    let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM inbox WHERE source='run-1'")
        .fetch_one(&actor.db)
        .await?;
    assert_eq!(attempts, 1, "the report was delivered all the same");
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
    crate::schedule::queue_due(&actor.db).await?;
    let queued: Vec<String> = sqlx::query_scalar("SELECT source FROM inbox ORDER BY position")
        .fetch_all(&actor.db)
        .await?;
    assert_eq!(queued, ["over", "other"]);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM schedules")
        .fetch_one(&actor.db)
        .await?;
    assert_eq!(left, 0, "neither schedule has a time left");
    Ok(())
}

#[tokio::test]
async fn a_run_cut_off_by_a_restart_is_reported_once() -> Result<()> {
    let actor = TestActor::new().await?;
    let mut db = actor.db.acquire().await?;
    crate::store::put(
        &mut db,
        "work",
        "session",
        &w::WorkSession {
            id: "session".into(),
            companion_id: "ene".into(),
            runs: vec![w::Run {
                id: "run".into(),
                outcome: w::Outcome::Running.into(),
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .await?;
    drop(db);
    let actor = actor.restart().await?;
    let waiting: Vec<(String, String, String)> =
        sqlx::query_as("SELECT source, companion_id, json_extract(event,'$.kind') FROM inbox")
            .fetch_all(&actor.db)
            .await?;
    assert_eq!(
        waiting,
        [("run".into(), "ene".into(), "work_ended".into())],
        "the run the last host cut off is reported"
    );
    let saved: w::WorkSession =
        crate::store::get(&mut *actor.db.acquire().await?, "work", "session")
            .await?
            .ok_or_else(|| anyhow::anyhow!("work missing"))?;
    assert_eq!(saved.runs[0].outcome, w::Outcome::Unknown);
    // A second start finds the run settled and says nothing again.
    let actor = actor.restart().await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM inbox")
            .fetch_one(&actor.db)
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn an_approval_event_whose_card_is_gone_is_dropped_without_a_turn() -> Result<()> {
    use ene_core::policy::PermissionIntent;

    let mut actor = TestActor::new().await?;
    let intent = PermissionIntent::new(
        "fixture",
        "write_note",
        serde_json::from_value(serde_json::json!({"text": "a note"}))?,
    )?;
    // A card the person answers, and the entry that announced it.
    let running = actor.test_run("ene");
    let _announced = crate::approval::ask(&mut actor, &running, intent.clone()).await?;
    let card = actor
        .approvals
        .pending
        .keys()
        .next()
        .cloned()
        .expect("a raised card");
    crate::approval::answer(
        &mut actor,
        w::ApprovalAnswer {
            id: card,
            choice: w::approval_answer::Choice::Deny.into(),
            ..Default::default()
        },
    )
    .await?;
    // A card the last host forgot, since cards live in memory only.
    crate::inbox::push(
        &mut *actor.db.acquire().await?,
        "ene",
        "before-restart",
        &Event::ApprovalPending {
            operation: "write_note".into(),
        },
    )
    .await?;
    // And a card still waiting for its answer.
    let running = actor.test_run("ene");
    let _announced = crate::approval::ask(&mut actor, &running, intent).await?;
    let waiting = actor
        .approvals
        .pending
        .keys()
        .next()
        .cloned()
        .expect("a raised card");
    crate::inbox::deliver(&mut actor).await?;
    let left: Vec<(String, i64)> = sqlx::query_as("SELECT source, attempts FROM inbox")
        .fetch_all(&actor.db)
        .await?;
    assert_eq!(
        left,
        [(waiting, 1)],
        "only the card still waiting is delivered; an answered or forgotten one is dropped"
    );
    Ok(())
}

#[tokio::test]
async fn deleting_a_schedule_removes_only_its_own_waiting_entry() -> Result<()> {
    let actor = TestActor::new().await?;
    // The once-only schedule already left its instruction to its entry, and
    // another companion's entry names the same source.
    for companion in ["ene", "other"] {
        crate::inbox::push(
            &mut *actor.db.acquire().await?,
            companion,
            "gone",
            &Event::ScheduleDue {
                instruction: "water the plants".into(),
            },
        )
        .await?;
    }
    sqlx::query("INSERT INTO schedules VALUES('cron','ene','tick','* * * * *','UTC',?)")
        .bind(now())
        .execute(&actor.db)
        .await?;
    let args = |id: &str| {
        serde_json::json!({"action": "delete", "id": id})
            .as_object()
            .cloned()
            .expect("an argument object")
    };
    assert_eq!(
        crate::schedule::schedule_tool(&actor, "ene", &args("gone")).await?,
        "Schedule removed."
    );
    let waiting: Vec<String> = sqlx::query_scalar("SELECT companion_id FROM inbox")
        .fetch_all(&actor.db)
        .await?;
    assert_eq!(waiting, ["other"], "another companion keeps its own entry");
    crate::schedule::schedule_tool(&actor, "ene", &args("cron")).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schedules")
            .fetch_one(&actor.db)
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn a_scheduled_turn_starts_its_work_once() -> Result<()> {
    let mut actor = TestActor::new().await?;
    crate::inbox::push(
        &mut *actor.db.acquire().await?,
        "ene",
        "evening",
        &Event::ScheduleDue {
            instruction: "summarize the notes".into(),
        },
    )
    .await?;
    let turn: String = sqlx::query_scalar("SELECT id FROM inbox")
        .fetch_one(&actor.db)
        .await?;
    let request = || w::WorkInput {
        companion_id: "ene".into(),
        instruction: "summarize the notes".into(),
        ..Default::default()
    };
    actor.submit_work(request(), Some(&turn)).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM inbox")
            .fetch_one(&actor.db)
            .await?,
        0,
        "the entry that asked for the work is taken as it starts"
    );
    let again = actor.submit_work(request(), Some(&turn)).await;
    assert_eq!(
        again.map(|_| ()).unwrap_err().to_string(),
        "this scheduled request already started its work"
    );
    Ok(())
}

#[tokio::test]
async fn a_repeated_attempt_does_not_tell_the_person_again() -> Result<()> {
    let mut actor = TestActor::new().await?;
    let mut events = actor.events.subscribe();
    crate::inbox::push(
        &mut *actor.db.acquire().await?,
        "ene",
        "run-1",
        &Event::WorkEnded {
            ending: Ending::Failed,
            report: "the model stopped".into(),
        },
    )
    .await?;
    crate::inbox::deliver(&mut actor).await?;
    assert_eq!(notices(&mut events), ["対話モデルを設定してください。"]);
    sqlx::query("UPDATE inbox SET ready_at=0")
        .execute(&actor.db)
        .await?;
    crate::inbox::deliver(&mut actor).await?;
    assert!(
        notices(&mut events).is_empty(),
        "the retry does not nag the person"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT attempts FROM inbox")
            .fetch_one(&actor.db)
            .await?,
        2,
        "the entry waits for another try"
    );
    Ok(())
}

#[tokio::test]
async fn the_inbox_migration_keeps_the_waiting_delivery_and_drops_the_started_one() -> Result<()> {
    let state = tempfile::tempdir()?;
    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(state.path().join("ene-v2.sqlite"))
            .create_if_missing(true)
            .foreign_keys(true),
    )
    .await?;
    sqlx::raw_sql(include_str!("../../migrations/0001_host.sql"))
        .execute(&db)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO schedules VALUES
             ('pending','ene','water the plants',NULL,'UTC',10),
             ('started','ene','buy milk',NULL,'UTC',20),
             ('cron','ene','tick','* * * * *','UTC',30);
         INSERT INTO schedule_deliveries(schedule_id,due,turn_id,ready_at,attempts,work_started)
         VALUES ('pending',10,'turn-pending',11,2,0),
                ('started',20,'turn-started',21,0,1),
                ('cron',30,'turn-cron',31,0,0);",
    )
    .execute(&db)
    .await?;
    sqlx::raw_sql(include_str!("../../migrations/0005_inbox.sql"))
        .execute(&db)
        .await?;
    let moved: Vec<(String, String, String, String, i64, i64)> = sqlx::query_as(
        "SELECT id, companion_id, source, json_extract(event,'$.instruction'), ready_at, attempts
         FROM inbox ORDER BY position",
    )
    .fetch_all(&db)
    .await?;
    assert_eq!(
        moved,
        [
            (
                "turn-pending".into(),
                "ene".into(),
                "pending".into(),
                "water the plants".into(),
                11,
                2
            ),
            (
                "turn-cron".into(),
                "ene".into(),
                "cron".into(),
                "tick".into(),
                31,
                0
            ),
        ],
        "a waiting delivery moves, keeping its turn, attempt count and wait"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT id FROM schedules")
            .fetch_all(&db)
            .await?,
        ["cron"],
        "a once-only schedule is carried by its entry now"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='schedule_deliveries'"
        )
        .fetch_one(&db)
        .await?,
        0
    );
    db.close().await;
    Ok(())
}
