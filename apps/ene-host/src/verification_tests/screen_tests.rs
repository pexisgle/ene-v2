use super::*;

fn screen_fixture_router() -> axum::Router {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};

    Router::new().route(
        "/v1/chat/completions",
        post(|Json(request): Json<Value>| async move {
            let result = request["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["content"].as_array().is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part["image_url"]["url"].as_str().is_some_and(|url| url.starts_with("data:image/jpeg;base64,/9j/"))
                        })
                    })
                })
            });
            let choice = if result {
                json!({"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Verified the screen image."}})
            } else if request["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|m| m["role"] == "tool"))
            {
                json!({"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Image not received."}})
            } else {
                assert!(request["tools"].as_array().is_some_and(|tools| tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "desktop")));
                json!({"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[
                    {"id":"capture","type":"function","function":{"name":"desktop","arguments":"{\"action\":\"screenshot\"}"}}
                ]}})
            };
            Json(json!({"id":"fixture","object":"chat.completion","created":1,"model":"fixture","choices":[choice]}))
        }),
    )
}

/// Publishes the chat-completions fixture, grants the desktop tool capability, and
/// activates the companion on the display. Returns the activation generation.
async fn seed_screen_work(actor: &mut Actor, endpoint: String) -> Result<u64> {
    use serde_json::json;

    let connection = actor
        .put_connection(w::ConnectionChange {
            mutation: mutation("provider", 0),
            connection: Some(w::Connection {
                name: "fixture".into(),
                endpoint,
                enabled: true,
                kind: w::ProviderKind::OpenaiCompatible.into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    let mut companion = actor.companion("ene").await?;
    companion.models.push(w::ModelSelection {
        role: w::model_selection::Role::Work.into(),
        connection_id: connection.id,
        model: "fixture".into(),
        image_input: Some(true),
        ..Default::default()
    });
    actor
        .put_companion(w::CompanionChange {
            mutation: mutation("companion", companion.revision),
            companion: Some(companion).into(),
            ..Default::default()
        })
        .await?;
    crate::device::register_device(actor, w::DeviceChange {
            mutation: mutation("device", 0),
            device: Some(w::Device {
                id: "test-display".into(),
                capabilities: vec![w::Capability {
                    name: "desktop.input".into(),
                    schema_json: json!({"type":"object","properties":{"action":{"const":"screenshot"}},"required":["action"],"additionalProperties":false}).to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .await?;
    crate::device::grants::set(
        actor,
        w::DeviceCapabilityChange {
            device_id: "test-display".into(),
            names: vec!["desktop.input".into()],
            mutation: mutation("grant-screen", 0),
            ..Default::default()
        },
    )
    .await?;
    let active = crate::device::activate(
        actor,
        w::ActivationRequest {
            companion_id: "ene".into(),
            mutation: mutation("activate", 0),
            device_id: "test-display".into(),
            ..Default::default()
        },
    )
    .await?;
    Ok(active.generation)
}

/// Answers the pending capture with a one-pixel frame and reports whether the
/// duplicate claim was rejected.
async fn deliver_screen_frame(host: &Host, operation_id: String, generation: u64) -> Result<bool> {
    use serde_json::json;

    let frame_id = uuid::Uuid::new_v4().to_string();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode(
        &[0, 0, 0],
        1,
        1,
        image::ExtendedColorType::Rgb8,
    )?;
    let rejected = host
        .call(move |actor| {
            Box::pin(async move {
                let claim = w::DeviceClaim {
                    device_id: "test-display".into(),
                    operation_id: operation_id.clone(),
                    generation,
                    ..Default::default()
                };
                crate::device::claim_device(actor, &claim)?;
                let rejected = crate::device::claim_device(actor, &claim).is_err();
                crate::device::complete_device(
                    actor,
                    w::DeviceResult {
                        device_id: "test-display".into(),
                        operation_id,
                        generation,
                        outcome: w::Outcome::Completed.into(),
                        result_json: json!({"frame_id":frame_id,"width":1,"height":1}).to_string(),
                        frame: Some(w::ScreenFrame {
                            id: frame_id,
                            width: 1,
                            height: 1,
                            jpeg,
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )?;
                Ok(rejected)
            })
        })
        .await?;
    Ok(rejected)
}

#[tokio::test]
async fn screen_capture_reaches_the_work_model_as_a_private_tool_image() -> Result<()> {
    use std::time::Duration;

    let router = screen_fixture_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let fixture = tokio::spawn(async move { axum::serve(listener, router).await });
    let root = tempfile::tempdir()?;
    let (host, actor) = start(root.path()).await?;
    let (mut events, mut operations, generation) = host
        .call(move |actor| {
            Box::pin(async move {
                let generation = seed_screen_work(actor, endpoint).await?;
                let (_, operations) =
                    crate::device::subscribe_operations(actor, "test-display".into(), generation)?;
                Ok((actor.events.subscribe(), operations, generation))
            })
        })
        .await?;

    let receipt = host
        .call(|actor| {
            Box::pin(actor.send_work(w::WorkInput {
                mutation: mutation("screen-work", 0),
                companion_id: "ene".into(),
                instruction: "Capture my current screen.".into(),
                ..Default::default()
            }))
        })
        .await?;
    let approval = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(Payload::Approval(card)) = events.recv().await?.payload {
                return Ok::<_, anyhow::Error>(card);
            }
        }
    })
    .await??;
    assert_eq!(approval.run_id, receipt.id);
    assert!(operations.try_recv().is_err());
    host.call(move |actor| {
        Box::pin(crate::approval::answer(
            actor,
            w::ApprovalAnswer {
                mutation: mutation("allow-screen", 0),
                id: approval.id,
                digest: approval.digest,
                choice: w::approval_answer::Choice::Allow.into(),
                ..Default::default()
            },
        ))
    })
    .await?;
    let command = tokio::time::timeout(Duration::from_secs(5), operations.recv()).await??;
    assert_eq!(command.run_id, receipt.id);
    assert!(
        deliver_screen_frame(&host, command.id, generation).await?,
        "a second claim on the same operation must be rejected"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(Payload::Work(work)) = events.recv().await?.payload
                && let Some(run) = work.runs.iter().find(|run| {
                    run.id == receipt.id
                        && run.outcome != w::Outcome::Running
                        && run.outcome != w::Outcome::Unspecified
                })
            {
                assert_eq!(run.instruction, "");
                assert_eq!(run.report, "");
                return Ok::<_, anyhow::Error>(run.outcome);
            }
        }
    })
    .await??;
    assert_eq!(outcome, w::Outcome::Completed);
    host.call(move |actor| {
        Box::pin(async move {
            let mut db = actor.db.acquire().await?;
            let session: w::WorkSession = crate::store::get(&mut db, "work", &receipt.session_id)
                .await?
                .context("saved work missing")?;
            assert_eq!(session.runs[0].report, "Verified the screen image.");
            Ok(())
        })
    })
    .await?;
    let journal = root.path().join("conversations/ene.jsonl");
    if journal.exists() {
        assert!(!std::fs::read_to_string(journal)?.contains("/9j/2Q=="));
    }
    host.shutdown.cancel();
    actor.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn interactive_capture_requires_the_target_stream_and_never_replays() -> Result<()> {
    use anyhow::Context as _;
    use serde_json::json;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let (generation, mut other, operation, action) = host
        .call(move |actor| {
            Box::pin(async move {
                let generation = seed_screen_work(actor, endpoint).await?;
                crate::device::register_device(
                    actor,
                    w::DeviceChange {
                        mutation: mutation("other-device", 0),
                        device: Some(w::Device {
                            id: "other-device".into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    },
                )
                .await?;
                let (_, other) =
                    crate::device::subscribe_operations(actor, "other-device".into(), 0)?;
                actor
                    .put_rule(w::RuleChange {
                        mutation: mutation("allow-capture", 0),
                        rule: Some(w::Rule {
                            operation: "desktop.input".into(),
                            effect_mode: w::RuleEffect::RULE_EFFECT_ALLOW.into(),
                            ..Default::default()
                        })
                        .into(),
                        ..Default::default()
                    })
                    .await?;
                let run = actor
                    .send_work(w::WorkInput {
                        mutation: mutation("capture-work", 0),
                        companion_id: "ene".into(),
                        instruction: "Capture my current screen.".into(),
                        ..Default::default()
                    })
                    .await?
                    .id;
                let active = actor
                    .work
                    .values()
                    .filter_map(|work| work.active.as_ref())
                    .find(|active| active.id == run)
                    .context("work run is active")?;
                let operation = Operation {
                    companion: "ene".into(),
                    run,
                    brief: String::new(),
                    cancel: active.cancel.clone(),
                };
                let action = crate::device::prepare_device(
                    actor,
                    "ene",
                    "desktop.input",
                    serde_json::from_value(json!({"action":"screenshot"}))?,
                )?;
                Ok((generation, other, operation, action))
            })
        })
        .await?;
    let authorization = host.authorize(&operation, action.clone()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            let refused = crate::device::dispatch(actor, &operation, &action, &authorization)
                .expect_err("target is offline");
            assert_eq!(
                refused.downcast_ref::<ApiError>().map(|error| error.1),
                Some("the active device is not connected")
            );
            assert!(matches!(
                other.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));

            let (pending, mut target) =
                crate::device::subscribe_operations(actor, "test-display".into(), generation)?;
            assert_eq!(pending, []);
            let _answer = crate::device::dispatch(actor, &operation, &action, &authorization)?;
            assert_eq!(target.try_recv()?.run_id, operation.run);
            drop(target);

            let (pending, mut target) =
                crate::device::subscribe_operations(actor, "test-display".into(), generation)?;
            assert_eq!(pending, []);
            assert!(matches!(
                target.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
            Ok(())
        })
    })
    .await?;
    drop(listener);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
