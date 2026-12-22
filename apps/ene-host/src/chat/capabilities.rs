use super::*;
use crate::{approval::Operation, device::grants::dialogue_tool};
use serde_json::Map;

/// The capabilities a call may name on the companion's active device. A sense
/// is no tool, so it is not among them.
fn available<'a>(actor: &'a Actor, companion: &str) -> Vec<&'a w::Capability> {
    actor
        .activations
        .get(companion)
        .and_then(|entry| actor.devices.get(entry.device_id.as_str()))
        .map_or_default(|device| device.callable().collect())
}

pub(super) async fn definitions(host: &Host, companion: &str) -> Result<Vec<ToolDefinition>> {
    definitions_matching(host, companion, |_| true).await
}

/// The tool definitions of the capabilities `keep` accepts, in the order the
/// device declared them.
///
/// The filter reads the capability's own facts, so a caller narrows what it may
/// call before any declaration becomes a tool: the quick reply answers with the
/// device's dialogue capabilities alone.
pub(super) async fn definitions_matching(
    host: &Host,
    companion: &str,
    keep: impl Fn(&w::Capability) -> bool,
) -> Result<Vec<ToolDefinition>> {
    let companion = companion.to_owned();
    let capabilities = host
        .call(move |actor| {
            Box::pin(async move {
                Ok::<Vec<w::Capability>, anyhow::Error>(
                    available(actor, &companion).into_iter().cloned().collect(),
                )
            })
        })
        .await?;
    capabilities
        .into_iter()
        .filter(keep)
        .filter_map(|cap| Some((dialogue_tool(&cap)?, cap)))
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
        brief: dialogue.direct().unwrap_or_default().to_owned(),
        cancel: dialogue.cancel.clone(),
    };
    let action = host
        .call(move |actor| {
            Box::pin(async move {
                let capability = available(actor, &companion)
                    .into_iter()
                    .find(|cap| dialogue_tool(cap).as_deref() == Some(name.as_str()))
                    .ok_or_else(|| missing("device capability no longer available"))?;
                let action =
                    crate::device::prepare_device(actor, &companion, &capability.name, input)?;
                super::tools::check_tool(actor, &dialogue, true).await?;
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
        input: "move".into(),
        cancel: host.shutdown.child_token(),
        trigger: Trigger::Group,
        deferred: Default::default(),
        guide: Default::default(),
    });
    let mut stream = host
        .call({
            let dialogue = dialogue.clone();
            move |actor| {
                Box::pin(async move {
                    actor
                        .conversations
                        .groups
                        .insert(dialogue.turn.clone(), Some("other".into()));
                    actor.conversations.turns.insert(
                        dialogue.companion.clone(),
                        crate::actor::Turn {
                            id: dialogue.turn.clone(),
                            cancel: dialogue.cancel.clone(),
                            partial_text: String::new(),
                        },
                    );
                    let body = w::Capability {
                        name: "body.motion".into(),
                        schema_json: "{}".into(),
                        read_only: true,
                        dialogue: true,
                        ..Default::default()
                    };
                    let (_, mut stream) =
                        crate::device::connect(actor, "desktop", vec![body]).await?;
                    while stream.try_recv().is_ok() {}
                    Ok(stream)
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
