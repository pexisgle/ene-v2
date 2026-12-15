use super::*;

/// Runs the device capability a work tool call names, if it names one.
pub(super) async fn invoke(
    host: &Host,
    context: &WorkContext,
    call: &ToolCall,
) -> Result<Option<ToolOutput>> {
    let name = call.function.name.clone();
    let args = call.function.arguments.clone();
    let companion = context.operation.companion.clone();
    let image_input = context.image_input;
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
                if capability == "desktop.input" && !image_input {
                    return Err(denied(
                        "the work model cannot see images; ask the user to assign one that \
                         accepts images for work in settings",
                    ));
                }
                crate::device::prepare_device(actor, &companion, &capability, args).map(Some)
            })
        })
        .await?;
    match action {
        Some(action) => dispatch(host, context, action).await.map(Some),
        None => Ok(None),
    }
}

async fn dispatch(host: &Host, context: &WorkContext, action: Action) -> Result<ToolOutput> {
    let response = host.run_device(&context.operation, action).await?;
    Ok(ToolOutput {
        text: response.result_json,
        frame: if context.image_input {
            response.frame.into_option()
        } else {
            None
        },
    })
}
