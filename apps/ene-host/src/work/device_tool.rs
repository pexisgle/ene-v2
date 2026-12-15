use super::*;

/// The device capability that captures and drives the screen.
const DESKTOP_INPUT: &str = "desktop.input";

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
    let latest = latest_frame(context);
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
                if capability == DESKTOP_INPUT {
                    if !image_input {
                        return Err(denied(
                            "the work model cannot see images; ask the user to assign one that \
                             accepts images for work in settings",
                        ));
                    }
                    check_frame(&args, latest.as_deref())?;
                }
                crate::device::prepare_device(actor, &companion, &capability, args)
                    .map(|action| Some((capability, action)))
            })
        })
        .await?;
    match action {
        Some((capability, action)) => dispatch(host, context, &capability, action).await.map(Some),
        None => Ok(None),
    }
}

fn latest_frame(context: &WorkContext) -> Option<String> {
    context
        .frame
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Refuses, before anyone is asked to approve it, a desktop action that names
/// no frame this run captured: the device would refuse it after approval, and
/// a small model often passes a window id from another tool instead.
fn check_frame(args: &Map<String, Value>, latest: Option<&str>) -> Result<()> {
    if args.get("action").and_then(Value::as_str) == Some("screenshot") {
        return Ok(());
    }
    let Some(latest) = latest else {
        return Err(invalid(
            "take a desktop screenshot first, then pass the frame_id it returned",
        ));
    };
    match args.get("frame_id").and_then(Value::as_str) {
        Some(frame) if frame == latest => Ok(()),
        _ => Err(invalid(
            "frame_id must be the one returned by the latest desktop screenshot; window ids \
             from other tools are not frames, and each action needs a fresh screenshot",
        )),
    }
}

async fn dispatch(
    host: &Host,
    context: &WorkContext,
    capability: &str,
    action: Action,
) -> Result<ToolOutput> {
    let response = host.run_device(&context.operation, action).await?;
    let frame = response.frame.into_option();
    if capability == DESKTOP_INPUT {
        // The device keeps a frame until an action uses it, so only a new
        // capture leaves one to name.
        *context
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            frame.as_ref().map(|frame| frame.id.clone());
    }
    Ok(ToolOutput {
        text: response.result_json,
        frame: if context.image_input { frame } else { None },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }

    #[test]
    fn a_desktop_action_must_name_the_latest_captured_frame() {
        let frame = "0b6f3b9e-8c51-4d1f-9a44-5a7c1d2e3f40";
        assert!(check_frame(&args(json!({"action":"screenshot"})), None).is_ok());
        for (call, latest) in [
            (json!({"action":"click","frame_id":frame,"x":1,"y":1}), None),
            (
                json!({"action":"click","frame_id":"68048","x":1,"y":1}),
                Some(frame),
            ),
            (json!({"action":"type_text","text":"hello"}), Some(frame)),
        ] {
            let error = check_frame(&args(call), latest).expect_err("refused");
            assert!(error.downcast_ref::<crate::error::ApiError>().is_some());
        }
        assert!(
            check_frame(
                &args(json!({"action":"click","frame_id":frame,"x":1,"y":1})),
                Some(frame)
            )
            .is_ok()
        );
    }
}
