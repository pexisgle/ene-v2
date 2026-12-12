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
                    .any(|tool| tool["function"]["name"] == "device_desktop_input")));
                json!({"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[
                    {"id":"capture","type":"function","function":{"name":"device_desktop_input","arguments":"{\"action\":\"screenshot\"}"}}
                ]}})
            };
            Json(json!({"id":"fixture","object":"chat.completion","created":1,"model":"fixture","choices":[choice]}))
        }),
    )
}

type Inbox = tokio::sync::mpsc::UnboundedReceiver<w::HostMessage>;

/// Publishes the chat-completions fixture, grants the desktop tool capability, and
/// activates the companion on the display.
async fn seed_screen_work(actor: &mut Actor, endpoint: String) -> Result<(u64, Inbox)> {
    seed_models(actor, endpoint, &[Role::Work], Some(true)).await?;
    let (number, inbox) = crate::device::connect(actor, "test-display", vec![screenshot()]).await?;
    crate::device::activate(
        actor,
        w::ActivationRequest {
            companion_id: "ene".into(),
            device_id: "test-display".into(),
            ..Default::default()
        },
    )
    .await?;
    Ok((number, inbox))
}

fn screenshot() -> w::Capability {
    let schema = serde_json::json!({"type":"object","properties":{"action":{"const":"screenshot"}},"required":["action"],"additionalProperties":false});
    w::Capability {
        name: "desktop.input".into(),
        schema_json: schema.to_string(),
        ..Default::default()
    }
}

/// The next operation the host offers, skipping watch lists and pings.
pub(super) async fn offered(inbox: &mut Inbox) -> Result<w::DeviceOperation> {
    let wait = async {
        loop {
            match inbox
                .recv()
                .await
                .context("the device link closed")?
                .payload
            {
                Some(w::host_message::Payload::Operation(operation)) => return Ok(*operation),
                _ => continue,
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), wait).await?
}

/// Whether the host sent `inbox` an operation it has not read yet.
pub(super) fn has_operation(inbox: &mut Inbox) -> bool {
    std::iter::from_fn(|| inbox.try_recv().ok()).any(|message| {
        matches!(
            message.payload,
            Some(w::host_message::Payload::Operation(_))
        )
    })
}

/// Answers the pending capture with a one-pixel frame and reports whether the
/// duplicate claim was rejected.
async fn deliver_screen_frame(host: &Host, operation_id: String) -> Result<bool> {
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
                crate::device::claim(actor, "test-display", &operation_id)?;
                let rejected = crate::device::claim(actor, "test-display", &operation_id).is_err();
                crate::device::result(
                    actor,
                    "test-display",
                    w::OperationResult {
                        id: operation_id,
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
    let (_, mut operations) = host
        .call(move |actor| Box::pin(async move { seed_screen_work(actor, endpoint).await }))
        .await?;

    let receipt = host
        .call(|actor| {
            Box::pin(actor.submit_work(
                w::WorkInput {
                    companion_id: "ene".into(),
                    instruction: "Capture my current screen.".into(),
                    ..Default::default()
                },
                None,
            ))
        })
        .await?;
    // A screenshot changes nothing, so it reaches the device without a card.
    let command = offered(&mut operations).await?;
    assert_eq!(command.run_id, receipt.id);
    assert!(
        deliver_screen_frame(&host, command.id).await?,
        "a second claim on the same operation must be rejected"
    );
    let session_id = receipt.session_id.clone();
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let session_id = session_id.clone();
            let saved = host
                .call(move |actor| {
                    Box::pin(async move {
                        let mut db = actor.db.acquire().await?;
                        crate::store::get::<w::WorkSession>(&mut db, "work", &session_id).await
                    })
                })
                .await?;
            if let Some(run) = saved.as_ref().and_then(|session| session.runs.first())
                && run.outcome != w::Outcome::Running
                && run.outcome != w::Outcome::Unspecified
            {
                return Ok::<_, anyhow::Error>(run.outcome);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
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
            let leaked: i64 = sqlx::query_scalar(
                "SELECT (SELECT count(*) FROM conversation_messages WHERE text LIKE '%/9j/2Q==%') \
                 + (SELECT count(*) FROM conversation_summaries WHERE text LIKE '%/9j/2Q==%')",
            )
            .fetch_one(&mut *db)
            .await?;
            assert_eq!(
                leaked, 0,
                "screen JPEG data must not be persisted in conversation history"
            );
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    actor.await?;
    fixture.abort();
    Ok(())
}

#[tokio::test]
async fn a_screen_operation_ends_with_the_connection_and_never_replays() -> Result<()> {
    use anyhow::Context as _;
    use serde_json::json;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let root = tempfile::tempdir()?;
    let (host, running) = start(root.path()).await?;
    let (number, mut other, operation, action) = host
        .call(move |actor| {
            Box::pin(async move {
                let (number, _) = seed_screen_work(actor, endpoint).await?;
                let (_, other) = crate::device::connect(actor, "other-device", vec![]).await?;
                actor
                    .put_rule(w::Rule {
                        operation: "desktop.input".into(),
                        effect: w::RuleEffect::Allow.into(),
                        ..Default::default()
                    })
                    .await?;
                let run = actor
                    .submit_work(
                        w::WorkInput {
                            companion_id: "ene".into(),
                            instruction: "Capture my current screen.".into(),
                            ..Default::default()
                        },
                        None,
                    )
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
                Ok((number, other, operation, action))
            })
        })
        .await?;
    let authorization = host.authorize(&operation, action.clone()).await?;
    host.call(move |actor| {
        Box::pin(async move {
            crate::device::disconnect(actor, "test-display", number);
            let refused = crate::device::dispatch(actor, &operation, &action, &authorization)
                .await
                .expect_err("target is offline");
            assert_eq!(
                refused.downcast_ref::<ApiError>().map(|error| error.1),
                Some("the active device is not connected")
            );
            assert!(!has_operation(&mut other));

            let (number, mut target) =
                crate::device::connect(actor, "test-display", vec![screenshot()]).await?;
            let (_, mut answer) =
                crate::device::dispatch(actor, &operation, &action, &authorization).await?;
            assert_eq!(offered(&mut target).await?.run_id, operation.run);
            crate::device::disconnect(actor, "test-display", number);
            let result = answer.try_recv()?;
            assert_eq!(result.outcome, w::Outcome::Failed);
            assert!(actor.device_ops.is_empty());

            let (_, mut target) =
                crate::device::connect(actor, "test-display", vec![screenshot()]).await?;
            assert!(!has_operation(&mut target));
            Ok(())
        })
    })
    .await?;
    drop(listener);
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
