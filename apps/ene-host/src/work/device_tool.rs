use super::*;

pub(super) async fn invoke(
    host: &Host,
    context: &WorkContext,
    call: ToolCall,
) -> Result<ToolOutput> {
    let args = call.function.arguments;
    let (capability, args) = if call.function.name.as_str() == "desktop" {
        ("desktop.input".to_owned(), args)
    } else {
        let capability = args
            .get("name")
            .and_then(Value::as_str)
            .context("capability name required")?;
        let args = args
            .get("arguments")
            .and_then(Value::as_object)
            .context("capability arguments required")?;
        (capability.to_owned(), args.clone())
    };
    if capability == "desktop.input" && !context.image_input {
        return Err(denied("the work model cannot read screenshots"));
    }
    if capability == "desktop.input"
        && !context.uncertain.lock().is_empty()
        && args.get("action").and_then(Value::as_str) != Some("screenshot")
    {
        return Ok(ToolOutput::from("The previous input outcome is uncertain. Do not repeat the input. Capture a screenshot to verify the actual result.".to_owned()));
    }
    let companion = context.operation.companion.clone();
    let action = host
        .call(move |actor| {
            Box::pin(
                async move { crate::device::prepare_device(actor, &companion, &capability, args) },
            )
        })
        .await?;
    dispatch(host, context, action).await
}

async fn dispatch(host: &Host, context: &WorkContext, action: Action) -> Result<ToolOutput> {
    let digest = action.digest()?;
    let side_effect =
        action.target().effect != Effect::Read || action.target().operation.starts_with("body.");
    if side_effect && context.uncertain.lock().contains(&digest) {
        return Err(super::runner::unknown_effect());
    }
    let response = host.run_device(&context.operation, action).await?;
    if side_effect && response.outcome == w::Outcome::Unknown {
        context.uncertain.lock().insert(digest);
    }
    Ok(ToolOutput {
        text: response.result_json,
        frame: if context.image_input {
            response.frame.into_option()
        } else {
            None
        },
    })
}

#[cfg(test)]
#[tokio::test]
async fn an_unanswered_body_action_is_dispatched_only_once() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, actor) = Actor::start(root.path().to_owned()).await?;
    let (action, mut operations) = host
        .call(|actor| {
            Box::pin(async move {
                let rx = crate::verification_tests::body_operation_stream(actor)?;
                Ok((
                    crate::device::prepare_device(actor, "ene", "body.motion", Map::new())?,
                    rx,
                ))
            })
        })
        .await?;
    let context = WorkContext {
        operation: Operation {
            companion: "ene".into(),
            run: String::new(),
            brief: String::new(),
            cancel: host.shutdown.child_token(),
        },
        search: None,
        tools: Default::default(),
        plugin_tools: Default::default(),
        uncertain: Default::default(),
        image_input: false,
    };
    let lost_reply = async {
        let published = operations.recv().await?;
        host.call(move |actor| {
            Box::pin(async move {
                actor
                    .device_ops
                    .remove(&published.id)
                    .context("operation missing")?;
                Ok(())
            })
        })
        .await
    };
    let (first, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(dispatch(&host, &context, action.clone()), lost_reply)
    })
    .await??;
    assert!(first.text.contains("OUTCOME_UNCERTAIN"));
    assert!(dispatch(&host, &context, action).await.is_err());
    assert!(operations.try_recv().is_err());
    host.shutdown.cancel();
    actor.await?;
    Ok(())
}
