use super::*;
use crate::{approval::Operation, device::DeviceCommands as _};
use serde_json::Map;

fn exposed(capability: &w::Capability, trigger: Trigger) -> bool {
    capability.name.starts_with("body.")
        || (!matches!(trigger, Trigger::Event | Trigger::Schedule)
            && capability.name.starts_with("eye.")
            && !capability.tool_name.is_empty())
}

fn alias(capability: &w::Capability) -> String {
    if capability.tool_name.is_empty() {
        crate::device::grants::tool_name(&capability.name)
    } else {
        capability.tool_name.clone()
    }
}

fn available<'a>(actor: &'a Actor, companion: &str) -> &'a [w::Capability] {
    actor
        .activations
        .get(companion)
        .and_then(|entry| actor.devices.get(entry.device_id.as_str()))
        .map_or(&[], |device| &device.capabilities)
}

pub(super) async fn definitions(
    host: &Host,
    companion: &str,
    trigger: Trigger,
) -> Result<Vec<ToolDefinition>> {
    let companion = companion.to_owned();
    let capabilities = host
        .call(move |actor| Box::pin(async move { Ok(available(actor, &companion).to_vec()) }))
        .await?;
    let mut names = std::collections::HashSet::new();
    capabilities
        .into_iter()
        .filter(|cap| exposed(cap, trigger))
        .filter_map(|cap| {
            let name = alias(&cap);
            names.insert(name.clone()).then_some((name, cap))
        })
        .map(|(name, cap)| {
            let mut description = cap.description;
            if !cap.presets.is_empty() {
                description.push_str(" Presets: ");
                description.push_str(&cap.presets.join(", "));
            }
            Ok(ToolDefinition::new(
                ToolName::new(name)?,
                description,
                serde_json::from_str::<Value>(&cap.schema_json)?,
            ))
        })
        .collect()
}

pub(super) async fn invoke(
    host: &Host,
    dialogue: &Dialogue,
    name: &str,
    input: Map<String, Value>,
) -> Result<String> {
    let companion = dialogue.companion.clone();
    let turn = dialogue.turn.clone();
    let name = name.to_owned();
    let operation = Operation {
        companion: companion.clone(),
        run: turn.clone(),
        brief: dialogue.direct.clone().unwrap_or_default(),
        cancel: dialogue.cancel.clone(),
    };
    let action = host
        .call(move |actor| {
            Box::pin(async move {
                if !actor
                    .turns
                    .get(&companion)
                    .is_some_and(|current| current.id == turn)
                {
                    return Err(invalid("dialogue turn is no longer active"));
                }
                let mut eligible = available(actor, &companion)
                    .iter()
                    .filter(|cap| exposed(cap, Trigger::User) && alias(cap) == name);
                let capability = eligible
                    .next()
                    .filter(|_| eligible.next().is_none())
                    .ok_or_else(|| missing("device capability no longer available"))?;
                actor.prepare_device(&companion, &capability.name, input)
            })
        })
        .await?;
    let reply = host.run_device(&operation, action).await?;
    Ok(reply.result_json)
}
