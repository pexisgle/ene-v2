//! The tool definitions a work run publishes to the model.

use super::*;

/// Read-only access to the companion's memories and mind. Work never writes
/// them, so these tools need no approval boundary of their own.
pub(super) fn mind_tools() -> Result<Vec<ToolDefinition>> {
    Ok(vec![
        ToolDefinition::new(
            ToolName::new("mind_recall")?,
            "Search the companion's memories for facts relevant to the work",
            json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":20}},"required":["query"],"additionalProperties":false}),
        ),
        ToolDefinition::new(
            ToolName::new("mind_read")?,
            "Read the companion's current mind state: emotion, relationship, tendencies and interests",
            json!({"type":"object","properties":{},"additionalProperties":false}),
        ),
    ])
}

/// One tool per capability the active device granted the companion, named
/// as in dialogue. Screen control needs a model that can read screenshots.
pub(super) async fn add_device_tools(
    host: &Host,
    companion: &str,
    image_input: bool,
    definitions: &mut Vec<ToolDefinition>,
) -> Result<()> {
    let target = companion.to_owned();
    let capabilities = host
        .call(move |actor| {
            Box::pin(async move {
                Ok(actor
                    .activations
                    .get(target.as_str())
                    .and_then(|active| actor.devices.get(active.device_id.as_str()))
                    .map_or_else(Vec::new, |device| device.capabilities.clone()))
            })
        })
        .await?;
    for capability in capabilities {
        // Left out silently, the screen reads as absent and the companion
        // cannot say why; offered unusable, the call explains it.
        if capability.name == "desktop.input" && !image_input {
            definitions.push(ToolDefinition::new(
                ToolName::new(crate::device::grants::tool_name(&capability.name))?,
                "Unavailable: the screen can be seen and operated only by a work model that \
                 accepts images. Tell the user to assign one for work in settings.",
                json!({"type": "object", "properties": {}}),
            ));
            continue;
        }
        definitions.push(ToolDefinition::new(
            ToolName::new(crate::device::grants::tool_name(&capability.name))?,
            capability.description,
            serde_json::from_str(&capability.schema_json)?,
        ));
    }
    Ok(())
}
