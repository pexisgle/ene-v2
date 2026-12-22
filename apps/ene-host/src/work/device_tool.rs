use super::*;

/// What a device result tells the model when it returned a picture the model
/// is not given, so that nothing is dropped in silence.
const PICTURE_DROPPED: &str = "(a picture was returned but this model is not given pictures)";

/// Runs the device capability a work tool call names, if it names one.
pub(super) async fn invoke(
    host: &Host,
    context: &WorkContext,
    call: &ToolCall,
) -> Result<Option<ToolOutput>> {
    let name = call.function.name.clone();
    let args = call.function.arguments.clone();
    let companion = context.operation.companion.clone();
    let action = host
        .call(move |actor| {
            Box::pin(async move {
                let capability = actor
                    .activations
                    .get(companion.as_str())
                    .and_then(|active| actor.devices.get(active.device_id.as_str()))
                    .and_then(|device| {
                        device.capabilities.iter().find(|capability| {
                            crate::device::grants::tool_name(&capability.name) == name
                        })
                    })
                    .map(|capability| capability.name.clone());
                let Some(capability) = capability else {
                    return Ok(None);
                };
                crate::device::prepare_device(actor, &companion, &capability, args).map(Some)
            })
        })
        .await?;
    match action {
        Some(action) => dispatch(host, context, action).await.map(Some),
        None => Ok(None),
    }
}

async fn dispatch(
    host: &Host,
    context: &WorkContext,
    action: PermissionIntent,
) -> Result<ToolOutput> {
    let response = host.run_device(&context.operation, action).await?;
    Ok(output(response, context.image_input))
}

/// What the model reads for a device result: its text, with the one picture a
/// capability may return kept for a model that reads pictures and named in the
/// text for a model that reads text alone.
fn output(response: w::OperationResult, image_input: bool) -> ToolOutput {
    let frame = response.frame.into_option();
    let mut text = response.result_json;
    let frame = if image_input {
        frame
    } else {
        if frame.is_some() {
            text.push('\n');
            text.push_str(PICTURE_DROPPED);
        }
        None
    };
    ToolOutput { text, frame }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(frame: Option<w::ScreenFrame>) -> w::OperationResult {
        w::OperationResult {
            id: "operation".into(),
            outcome: w::Outcome::Completed.into(),
            result_json: r#"{"text":"the screen"}"#.into(),
            frame: frame.into(),
            ..Default::default()
        }
    }

    fn picture() -> w::ScreenFrame {
        w::ScreenFrame {
            id: "9b6f3f6e-0000-4000-8000-000000000000".into(),
            jpeg: vec![1, 2, 3],
            width: 4,
            height: 4,
            ..Default::default()
        }
    }

    /// A picture reaches a model that reads pictures, and a model that reads
    /// text alone is told that one was returned instead of losing it silently.
    #[test]
    fn a_picture_is_kept_for_a_model_that_reads_one_and_named_for_a_model_that_does_not() {
        let kept = output(answered(Some(picture())), true);
        assert_eq!(kept.text, r#"{"text":"the screen"}"#);
        assert!(kept.frame.is_some());
        let named = output(answered(Some(picture())), false);
        assert!(named.frame.is_none());
        assert_eq!(
            named.text,
            format!("{}\n{PICTURE_DROPPED}", r#"{"text":"the screen"}"#)
        );
        // A result without a picture is the text alone, whichever the model
        // reads.
        for image_input in [true, false] {
            let plain = output(answered(None), image_input);
            assert_eq!(plain.text, r#"{"text":"the screen"}"#);
            assert!(plain.frame.is_none());
        }
    }
}
