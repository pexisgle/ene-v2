use super::*;
use crate::approval::Operation;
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
    dialogue: &std::sync::Arc<Dialogue>,
    name: &str,
    input: Map<String, Value>,
) -> Result<String> {
    let companion = dialogue.companion.clone();
    let turn = dialogue.turn.clone();
    let name = name.to_owned();
    let dialogue = dialogue.clone();
    let operation = Operation {
        companion: companion.clone(),
        run: turn.clone(),
        brief: dialogue.direct.clone().unwrap_or_default(),
        cancel: dialogue.cancel.clone(),
    };
    let action = host
        .call(move |actor| {
            Box::pin(async move {
                let mut eligible = available(actor, &companion)
                    .iter()
                    .filter(|cap| exposed(cap, Trigger::User) && alias(cap) == name);
                let capability = eligible
                    .next()
                    .filter(|_| eligible.next().is_none())
                    .ok_or_else(|| missing("device capability no longer available"))?;
                let action =
                    crate::device::prepare_device(actor, &companion, &capability.name, input)?;
                super::tools::check_tool(
                    actor,
                    &dialogue,
                    action.target().operation.starts_with("body."),
                )
                .await?;
                Ok(action)
            })
        })
        .await?;
    let reply = host.run_device(&operation, action).await?;
    Ok(reply.result_json)
}

#[cfg(test)]
#[tokio::test]
async fn losing_dialogue_cannot_publish_a_body_operation() -> Result<()> {
    let state = tempfile::tempdir()?;
    let (host, running) = Actor::start(state.path().to_owned()).await?;
    let dialogue = std::sync::Arc::new(Dialogue {
        companion: "ene".into(),
        turn: "group".into(),
        direct: Some("move".into()),
        cancel: host.shutdown.child_token(),
        grouped: true,
        scheduled: false,
        deferred: Default::default(),
    });
    let mut stream = host
        .call({
            let dialogue = dialogue.clone();
            move |actor| {
                Box::pin(async move {
                    actor
                        .groups
                        .insert(dialogue.turn.clone(), Some("other".into()));
                    actor.turns.insert(
                        dialogue.companion.clone(),
                        crate::actor::Turn {
                            id: dialogue.turn.clone(),
                            cancel: dialogue.cancel.clone(),
                            partial_text: String::new(),
                        },
                    );
                    crate::verification_tests::body_operation_stream(actor)
                })
            }
        })
        .await?;
    let name = crate::device::grants::tool_name("body.motion");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        invoke(&host, &dialogue, &name, Map::new()),
    )
    .await?;
    assert!(
        result
            .expect_err("other owns the utterance")
            .to_string()
            .contains("owns this utterance")
    );
    assert!(stream.try_recv().is_err());
    host.shutdown.cancel();
    running.await?;
    Ok(())
}
