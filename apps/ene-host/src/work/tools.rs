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
/// as in dialogue. A sense is no tool, so it is not offered.
pub(super) async fn add_device_tools(
    host: &Host,
    companion: &str,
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
                    .map_or_else(Vec::new, |device| device.callable().cloned().collect()))
            })
        })
        .await?;
    for capability in capabilities {
        definitions.push(ToolDefinition::new(
            ToolName::new(crate::device::grants::tool_name(&capability.name))?,
            capability.description,
            serde_json::from_str(&capability.schema_json)?,
        ));
    }
    Ok(())
}
