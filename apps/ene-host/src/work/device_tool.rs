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
            Box::pin(async move { actor.prepare_device(&companion, &capability, args) })
        })
        .await?;
    let digest = action.digest()?;
    let response = host.run_device(&context.operation, action).await?;
    if response.outcome == w::Outcome::Unknown {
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
