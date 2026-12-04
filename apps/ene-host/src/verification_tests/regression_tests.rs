use super::*;
use crate::actor::now;
use ene_core::mind::{Message, Role};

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
                crate::schedule::tick_schedule(actor).await?;
                assert!(
                    actor.conversations.turns.is_empty(),
                    "there is no dialogue model"
                );
                let turn =
                    sqlx::query_scalar::<_, String>("SELECT turn_id FROM schedule_deliveries")
                        .fetch_one(&actor.db)
                        .await?;
                Ok(turn)
            })
        })
        .await?;
    host.shutdown.cancel();
    running.await?;

    let (host, running) = start(root.path()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            let stored = sqlx::query_scalar::<_, String>("SELECT turn_id FROM schedule_deliveries")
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
    host.shutdown.cancel();
    running.await?;

    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            sqlx::query("UPDATE schedule_deliveries SET ready_at=0")
                .execute(&actor.db)
                .await?;
            crate::schedule::tick_schedule(actor).await?;
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM schedules")
                    .fetch_one(&actor.db)
                    .await?,
                0
            );
            assert_eq!(actor.journal("ene").await?.len(), 1);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn changing_one_companions_device_leaves_the_other_subscription_live() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let mut other = actor.companion("ene").await?;
            other.id = "other".into();
            actor
                .put_companion(w::CompanionChange {
                    mutation: mutation("other-companion", 0),
                    companion: Some(other).into(),
                    ..Default::default()
                })
                .await?;
            for device in ["one", "two"] {
                crate::device::register_device(
                    actor,
                    w::DeviceChange {
                        mutation: mutation(device, 0),
                        device: Some(w::Device {
                            id: device.into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?;
            }
            let first = crate::device::activate(actor, activation("ene", "one", "first")).await?;
            let other =
                crate::device::activate(actor, activation("other", "two", "second")).await?;
            let changed = crate::device::activate(actor, activation("ene", "two", "third")).await?;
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
    host.shutdown.cancel();
    running.await?;
    let (host, running) = start(root.path()).await?;
    let snapshot = host.call(|actor| Box::pin(actor.snapshot())).await?;
    assert_eq!(snapshot.activations.len(), 2);
    assert!(
        snapshot
            .activations
            .iter()
            .all(|entry| entry.device_id == "two")
    );
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

fn activation(companion: &str, device: &str, key: &str) -> w::ActivationRequest {
    w::ActivationRequest {
        companion_id: companion.into(),
        device_id: device.into(),
        mutation: mutation(key, 0),
        ..Default::default()
    }
}

#[tokio::test]
async fn always_allow_matches_different_arguments_but_rejects_changed_revision() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let action_a = Action::new(
        Target {
            receiver: "mcp/server-1".into(),
            revision: "rev-1".into(),
            operation: "fetch".into(),
            effect: Effect::Send,
            device: None,
        },
        serde_json::Map::from_iter([("path".into(), serde_json::json!("a.txt"))]),
    )?;
    let action_b = Action::new(
        Target {
            receiver: "mcp/server-1".into(),
            revision: "rev-1".into(),
            operation: "fetch".into(),
            effect: Effect::Send,
            device: None,
        },
        serde_json::Map::from_iter([("path".into(), serde_json::json!("b.txt"))]),
    )?;
    let action_rev2 = Action::new(
        Target {
            receiver: "mcp/server-1".into(),
            revision: "rev-2".into(),
            operation: "fetch".into(),
            effect: Effect::Send,
            device: None,
        },
        serde_json::Map::from_iter([("path".into(), serde_json::json!("b.txt"))]),
    )?;
    let rule_digest = action_a.rule_digest()?;
    host.call(move |actor| {
        Box::pin(async move {
            actor
                .put_rule(w::RuleChange {
                    mutation: mutation("always-rule", 0),
                    rule: Some(w::Rule {
                        digest: rule_digest,
                        operation: "fetch".into(),
                        receiver: "mcp/server-1".into(),
                        effect: "send".into(),
                        effect_mode: w::RuleEffect::Allow.into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                })
                .await?;
            let settings = actor.settings().await?;
            let policy = settings.policy.into_option().unwrap_or_default();
            let stage_b = crate::approval::evaluate(&action_b, &policy, &settings.rules)?;
            assert_eq!(stage_b, ene_core::policy::Gate::Allow);
            let stage_rev2 = crate::approval::evaluate(&action_rev2, &policy, &settings.rules)?;
            assert_eq!(
                stage_rev2,
                ene_core::policy::Gate::Assess {
                    standing_allowed: true
                }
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
async fn put_rule_enforces_wildcard_allow_and_explicit_deny_precedence() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let read_action = Action::new(
        Target {
            receiver: "workspace/local".into(),
            revision: "rev-1".into(),
            operation: "work.read".into(),
            effect: Effect::Read,
            device: None,
        },
        serde_json::Map::from_iter([("path".into(), serde_json::json!("README.md"))]),
    )?;
    let write_action = Action::new(
        Target {
            receiver: "workspace/local".into(),
            revision: "rev-1".into(),
            operation: "work.write".into(),
            effect: Effect::Write,
            device: None,
        },
        serde_json::Map::from_iter([("path".into(), serde_json::json!("notes.txt"))]),
    )?;
    host.call(move |actor| {
        Box::pin(async move {
            actor
                .put_rule(w::RuleChange {
                    mutation: mutation("allow-work", 0),
                    rule: Some(w::Rule {
                        operation: "work.*".into(),
                        effect_mode: w::RuleEffect::Allow.into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                })
                .await?;
            let settings = actor.settings().await?;
            let policy = settings.policy.into_option().unwrap_or_default();
            assert_eq!(
                crate::approval::evaluate(&read_action, &policy, &settings.rules)?,
                ene_core::policy::Gate::Allow
            );
            assert_eq!(
                crate::approval::evaluate(&write_action, &policy, &settings.rules)?,
                ene_core::policy::Gate::Allow
            );
            actor
                .put_rule(w::RuleChange {
                    mutation: mutation("deny-write", 0),
                    rule: Some(w::Rule {
                        operation: "work.write".into(),
                        effect_mode: w::RuleEffect::Deny.into(),
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                })
                .await?;
            let settings = actor.settings().await?;
            let policy = settings.policy.into_option().unwrap_or_default();
            assert_eq!(
                crate::approval::evaluate(&write_action, &policy, &settings.rules)?,
                ene_core::policy::Gate::Deny
            );
            assert_eq!(
                crate::approval::evaluate(&read_action, &policy, &settings.rules)?,
                ene_core::policy::Gate::Allow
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
async fn model_role_fallback_resolves_secondary_roles_from_dialogue_and_work() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let conn = actor
                .put_connection(w::ConnectionChange {
                    mutation: mutation("conn-1", 0),
                    connection: Some(w::Connection {
                        id: "mock-llm".into(),
                        name: "Mock LLM".into(),
                        kind: w::ProviderKind::Plugin.into(),
                        plugin_id: "openai-compatible".into(),
                        entrypoint: "models".into(),
                        endpoint: "http://127.0.0.1:9999/v1".into(),
                        enabled: true,
                        ..Default::default()
                    })
                    .into(),
                    ..Default::default()
                })
                .await?;
            let mut companion = actor.companion("ene").await?;
            companion.models = vec![w::ModelSelection {
                role: w::model_selection::Role::Dialogue.into(),
                connection_id: conn.id.clone(),
                model: "dialogue-model".into(),
                ..Default::default()
            }];
            let companion = actor
                .put_companion(w::CompanionChange {
                    mutation: mutation("comp-1", companion.revision),
                    companion: Some(companion).into(),
                    ..Default::default()
                })
                .await?;
            for role in [
                w::model_selection::Role::Work,
                w::model_selection::Role::Reflection,
                w::model_selection::Role::Perception,
                w::model_selection::Role::Policy,
            ] {
                let (sel, _) = actor.selection(&companion, role).await?;
                assert_eq!(sel.model, "dialogue-model");
            }
            let mut companion = companion;
            companion.models.push(w::ModelSelection {
                role: w::model_selection::Role::Work.into(),
                connection_id: conn.id.clone(),
                model: "work-model".into(),
                ..Default::default()
            });
            let companion = actor
                .put_companion(w::CompanionChange {
                    mutation: mutation("comp-2", companion.revision),
                    companion: Some(companion).into(),
                    ..Default::default()
                })
                .await?;
            let (policy_sel, _) = actor
                .selection(&companion, w::model_selection::Role::Policy)
                .await?;
            assert_eq!(policy_sel.model, "work-model");
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn superseded_memory_is_excluded_from_search_and_recall() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let (old, updated) = host
        .call(|actor| {
            Box::pin(async move {
                let old = crate::memory::change_memory(
                    actor,
                    w::MemoryChange {
                        mutation: mutation("mem-old", 0),
                        operation: w::memory_change::Operation::Remember.into(),
                        memory: Some(w::Memory {
                            companion_id: "ene".into(),
                            text: "旧好物はメロンソーダ".into(),
                            importance: 5,
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?;
                let old = applied_memory(old);
                let updated = crate::memory::change_memory(
                    actor,
                    w::MemoryChange {
                        mutation: mutation("mem-new", old.revision),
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
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn busy_companions_do_not_fill_the_delivery_batch() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| Box::pin(async {
        actor.conversations.turns.insert("busy".into(), crate::actor::Turn {
            id: "dialogue".into(),
            cancel: actor.host.shutdown.child_token(),
            partial_text: String::new(),
        });
        for index in 0..33 {
            let id = format!("schedule-{index}");
            let companion = if index < 32 { "busy" } else { "ene" };
            sqlx::query("INSERT INTO schedules VALUES(?,?,'remind me',NULL,'UTC',?)")
                .bind(&id).bind(companion).bind(index).execute(&actor.db).await?;
            sqlx::query("INSERT INTO schedule_deliveries(schedule_id,due,turn_id,ready_at) VALUES(?,?,?,?)")
                .bind(&id).bind(index).bind(&id).bind(index).execute(&actor.db).await?;
        }
        crate::schedule::tick_schedule(actor).await?;
        let attempted: Vec<String> = sqlx::query_scalar(
            "SELECT schedule_id FROM schedule_deliveries WHERE attempts > 0",
        ).fetch_all(&actor.db).await?;
        assert_eq!(attempted, ["schedule-32"]);
        Ok(())
    })).await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn overdue_cron_schedule_advances_from_now_without_catchup_storm() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let two_hours_ago = now() - 7200;
            sqlx::query("INSERT INTO schedules VALUES('cron-1','ene','tick','* * * * *','UTC',?)")
                .bind(two_hours_ago)
                .execute(&actor.db)
                .await?;
            crate::schedule::tick_schedule(actor).await?;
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
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn subscribe_with_recent_cursor_replays_delta_events() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let (initial, _) = actor.subscribe_since(None).await?;
            assert_eq!(initial.len(), 1);
            assert!(matches!(initial[0].payload, Some(Payload::Snapshot(_))));
            let cursor = initial[0].cursor.as_option().cloned();
            actor.emit(Payload::Notice(Box::new(w::Notice {
                companion_id: "ene".into(),
                text: "delta-1".into(),
                ..Default::default()
            })));
            let (replayed, _) = actor.subscribe_since(cursor).await?;
            assert_eq!(replayed.len(), 1);
            assert!(matches!(replayed[0].payload, Some(Payload::Notice(_))));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn reconnect_snapshots_the_active_reply_before_resuming_live_deltas() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    host.call(|actor| Box::pin(async {
        let (_, mut first) = actor.subscribe_since(None).await?;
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

        let (initial, mut reconnected) = actor.subscribe_since(None).await?;
        let [event] = initial.as_slice() else { anyhow::bail!("expected an initial snapshot") };
        let Some(Payload::Snapshot(snapshot)) = &event.payload else { anyhow::bail!("expected an initial snapshot") };
        assert_eq!(snapshot.active_turns, [w::ActiveTurn {
            companion_id: "ene".into(), turn_id: "reply".into(), partial_text: "while offline".into(), ..Default::default()
        }]);
        actor.emit_delta(delta("reply", " after reconnect", false));
        let update = reconnected.try_recv()?;
        assert_eq!(update.cursor.sequence, event.cursor.sequence + 1);
        assert!(matches!(update.payload, Some(Payload::Delta(delta)) if delta.turn_id == "reply" && delta.text == " after reconnect"));
        actor.cancel_turn("ene").await;
        assert_eq!(actor.snapshot().await?.active_turns, []);
        Ok(())
    })).await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn search_probe_validates_endpoint_and_mcp_stdio_credential_policy() -> Result<()> {
    let router =
        axum::Router::new().fallback(|| async { axum::Json(serde_json::json!({"results": []})) });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let cancel = host.shutdown.child_token();
    let base_clone = base.clone();
    let stdio_no_var = host
        .call(move |actor| {
            Box::pin(async move {
                let search = actor
                    .put_connection(w::ConnectionChange {
                        mutation: mutation("search-1", 0),
                        connection: Some(w::Connection {
                            id: "searx".into(),
                            name: "SearXNG".into(),
                            kind: w::ProviderKind::Search.into(),
                            adapter: "searxng".into(),
                            endpoint: base_clone,
                            enabled: true,
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                crate::web_search::probe(&actor.models, &search, &cancel).await?;

                let stdio_no_var = actor
                    .put_connection(w::ConnectionChange {
                        mutation: mutation("stdio-1", 0),
                        connection: Some(w::Connection {
                            id: "stdio-no-var".into(),
                            name: "Stdio No Var".into(),
                            kind: w::ProviderKind::McpStdio.into(),
                            command: "echo".into(),
                            enabled: true,
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                Ok(stdio_no_var)
            })
        })
        .await?;
    let err = crate::configuration::credential::set(
        host.clone(),
        [1; 32],
        w::CredentialChange {
            mutation: mutation("cred-reject", stdio_no_var.revision),
            connection_id: stdio_no_var.id,
            secret: Some("secret".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(
        err.is_err(),
        "McpStdio without secret_env_var must reject credential"
    );
    host.shutdown.cancel();
    running.await?;
    server.abort();
    Ok(())
}
