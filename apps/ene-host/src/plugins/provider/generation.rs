//! Conversion between one brokered model turn and the host's Rig history.
use super::PluginProvider;
use anyhow::{Context, Result, bail, ensure};
use ene_plugin::{
    Event, GenerationEvent, GenerationMessage, GenerationPart, GenerationRequest, GenerationStop,
    GenerationTool, GenerationUsage, Operation,
};
use futures_util::TryFutureExt as _;
use rig_core::{
    completion::{CompletionRequest, CompletionResponse, FinishReason, Usage},
    message::{
        AssistantContent, DocumentSourceKind, Image, Message, MimeType as _, Opaque, Origin,
        ToolCall, ToolFunction, ToolName, ToolResultContent, UserContent,
    },
};
use serde_json::{Map, Value};
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_TURN_BYTES: usize = 4 * 1024 * 1024;
const MAX_TURN_PARTS: usize = 1024;

impl PluginProvider {
    /// Negotiation belongs to the verified code snapshot, not to a mutable connection option.
    pub(crate) async fn llm_capabilities(&self) -> Result<ene_plugin::LlmCapabilities> {
        let capabilities = self
            .llm
            .get_or_try_init(|| async {
                let cancel = CancellationToken::new();
                let _guard = cancel.clone().drop_guard();
                let instance = super::Instance::load(
                    self.package.clone(),
                    self.connection.entrypoint.clone(),
                    &cancel,
                )
                .await?;
                instance
                    .llm_capabilities()
                    .context("plugin does not serve generation")
            })
            .await?;
        Ok(*capabilities)
    }

    pub(crate) async fn generate(
        &self,
        model: &str,
        request: &CompletionRequest,
        capabilities: ene_plugin::LlmCapabilities,
        progress: Option<&mpsc::Sender<Option<String>>>,
    ) -> Result<CompletionResponse> {
        let origin = Origin::new(
            format!("ene.generation.{}", self.package.revision),
            self.connection.id.clone(),
            model,
        );
        let request = GenerationRequest {
            endpoint: self.endpoint().to_owned(),
            options: self.options.clone(),
            model: model.to_owned(),
            messages: request
                .chat_history
                .iter()
                .map(|m| message(m, &origin))
                .collect::<Result<_>>()?,
            tools: request
                .tools
                .iter()
                .filter(|_| capabilities.tool_calls)
                .map(|tool| GenerationTool {
                    name: tool.name.to_string(),
                    description: tool.description.clone(),
                    parameters: tool.parameters.clone(),
                })
                .collect(),
            max_tokens: request.max_tokens,
        };
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let (tx, mut rx) = mpsc::channel(32);
        let collect = async {
            let mut turn = Turn::default();
            while let Some(event) = rx.recv().await {
                let Event::Generation { event } = event else {
                    bail!("unexpected generation event")
                };
                let delta = match &event {
                    GenerationEvent::Text { text } if !text.is_empty() => Some(text.clone()),
                    _ => None,
                };
                turn.accept(event, capabilities.tool_calls)?;
                if let (Some(progress), Some(delta)) = (progress, delta) {
                    let _closed = progress.send(Some(delta)).await;
                }
            }
            turn.finish(origin)
        };
        // Dropping either side revokes the invocation. Even a terminal event cannot
        // release a tool proposal until the guest returns and the revision check passes.
        let invoke = self
            .invoke_events(Operation::Generate { request }, &cancel, tx)
            .map_ok(|_| ());
        let ((), result) = tokio::try_join!(invoke, collect)?;
        Ok(result)
    }
}

fn message(message: &Message, origin: &Origin) -> Result<GenerationMessage> {
    match message {
        Message::System { content } => Ok(GenerationMessage::System {
            text: content.clone(),
        }),
        Message::User { content } => {
            let content = content
                .iter()
                .map(|part| {
                    Ok(match part {
                        UserContent::Text(text) => GenerationPart::Text {
                            text: text.text.clone(),
                        },
                        UserContent::Image(value) => image(value)?,
                        UserContent::ToolResult(result) => GenerationPart::ToolResult {
                            id: result.call.to_string(),
                            name: result.name.to_string(),
                            is_error: result.is_error,
                            content: result
                                .content
                                .iter()
                                .map(|part| {
                                    Ok(match part {
                                        ToolResultContent::Text(text) => GenerationPart::Text {
                                            text: text.text.clone(),
                                        },
                                        ToolResultContent::Image(value) => image(value)?,
                                        ToolResultContent::Json { value } => GenerationPart::Json {
                                            value: value.clone(),
                                        },
                                    })
                                })
                                .collect::<Result<_>>()?,
                        },
                        _ => bail!("unsupported generation input"),
                    })
                })
                .collect::<Result<_>>()?;
            Ok(GenerationMessage::User { content })
        }
        Message::Assistant(turn) => {
            let mut content = Vec::new();
            let mut context = None;
            for part in &turn.content {
                match part {
                    AssistantContent::Text(text) => content.push(GenerationPart::Text {
                        text: text.text.clone(),
                    }),
                    AssistantContent::ToolCall(call) => content.push(GenerationPart::ToolCall {
                        id: call.id.to_string(),
                        name: call.function.name.to_string(),
                        arguments: call.function.arguments.clone(),
                    }),
                    AssistantContent::Image(value) => content.push(image(value)?),
                    AssistantContent::Opaque(value)
                        if value.replay && turn.origin.as_ref() == Some(origin) =>
                    {
                        context = Some(value.item.clone())
                    }
                    AssistantContent::Opaque(_) | AssistantContent::Reasoning(_) => {}
                    _ => bail!("unsupported assistant content"),
                }
            }
            Ok(GenerationMessage::Assistant { content, context })
        }
    }
}

fn image(value: &Image) -> Result<GenerationPart> {
    let DocumentSourceKind::Base64(data) = &value.data else {
        bail!("unsupported image source")
    };
    let media_type = value
        .media_type
        .as_ref()
        .context("missing image type")?
        .to_mime_type()
        .to_owned();
    Ok(GenerationPart::Image {
        data: data.clone(),
        media_type,
    })
}

enum Part {
    Text(String),
    Call {
        id: String,
        name: ToolName,
        json: String,
    },
}

#[derive(Default)]
struct Turn {
    parts: Vec<Part>,
    calls: HashMap<String, usize>,
    bytes: usize,
    end: Option<(GenerationStop, GenerationUsage, Option<Value>)>,
}

impl Turn {
    fn accept(&mut self, event: GenerationEvent, allow_tools: bool) -> Result<()> {
        ensure!(self.end.is_none(), "extra generation event after finish");
        match event {
            GenerationEvent::Text { text } => {
                self.bytes += text.len();
                if let Some(Part::Text(previous)) = self.parts.last_mut() {
                    previous.push_str(&text);
                } else {
                    self.parts.push(Part::Text(text));
                }
            }
            GenerationEvent::ToolArguments { id, name, fragment } => {
                ensure!(
                    allow_tools && !id.is_empty() && id.len() <= 256,
                    "invalid tool call"
                );
                self.bytes += fragment.len();
                if let Some(name) = name {
                    ensure!(
                        name.len() <= 256 && !self.calls.contains_key(&id),
                        "invalid tool call start"
                    );
                    self.calls.insert(id.clone(), self.parts.len());
                    self.parts.push(Part::Call {
                        id,
                        name: ToolName::new(name)?,
                        json: fragment,
                    });
                } else {
                    let index = self.calls.get(&id).context("unknown tool call")?;
                    let Part::Call { json, .. } = &mut self.parts[*index] else {
                        bail!("invalid tool call")
                    };
                    json.push_str(&fragment);
                }
            }
            GenerationEvent::Finish {
                reason,
                usage,
                context,
            } => {
                let has_calls = !self.calls.is_empty();
                ensure!(
                    (reason == GenerationStop::ToolCalls) == has_calls,
                    "inconsistent generation stop reason"
                );
                self.end = Some((reason, usage, context));
            }
        }
        ensure!(
            self.bytes <= MAX_TURN_BYTES && self.parts.len() <= MAX_TURN_PARTS,
            "generation output limit reached"
        );
        Ok(())
    }

    fn finish(self, origin: Origin) -> Result<CompletionResponse> {
        let (stop, reported, context) = self.end.context("incomplete generation")?;
        let mut choice = Vec::new();
        for part in self.parts {
            choice.push(match part {
                Part::Text(text) => AssistantContent::text(text),
                Part::Call { id, name, json } => {
                    let arguments: Map<String, Value> = serde_json::from_str(&json)
                        .map_err(|_| anyhow::anyhow!("invalid tool call arguments"))?;
                    AssistantContent::ToolCall(ToolCall::from_wire(
                        id,
                        ToolFunction::new(name, Value::Object(arguments)),
                    ))
                }
            });
        }
        if let Some(item) = context {
            choice.push(AssistantContent::Opaque(Opaque { item, replay: true }));
        }
        let mut usage = Usage::default();
        usage.input_tokens = reported.input_tokens;
        usage.output_tokens = reported.output_tokens;
        usage.total_tokens = reported
            .total_tokens
            .or_else(|| reported.input_tokens?.checked_add(reported.output_tokens?));
        let finish = match stop {
            GenerationStop::Stop => FinishReason::Stop,
            GenerationStop::Length => FinishReason::Length,
            GenerationStop::ToolCalls => FinishReason::ToolCalls,
        };
        Ok(CompletionResponse::new(choice, usage, origin, Value::Null).with_finish_reason(finish))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(name: Option<&str>, fragment: &str) -> GenerationEvent {
        GenerationEvent::ToolArguments {
            id: "id".into(),
            name: name.map(str::to_owned),
            fragment: fragment.into(),
        }
    }

    fn end() -> GenerationEvent {
        GenerationEvent::Finish {
            reason: GenerationStop::ToolCalls,
            usage: GenerationUsage::default(),
            context: Some(json!({"signature":"abc"})),
        }
    }

    #[test]
    fn only_complete_well_formed_calls_reach_the_tool_loop() -> Result<()> {
        let origin = Origin::new("ene.test", "fixture", "model");
        let mut turn = Turn::default();
        assert!(turn.accept(args(Some("lookup"), "{"), false).is_err());
        assert!(turn.accept(args(None, "{}"), true).is_err());
        turn.accept(args(Some("lookup"), "{\"x\":"), true)?;
        assert!(turn.accept(args(Some("lookup"), ""), true).is_err());
        turn.accept(args(None, "7}"), true)?;
        assert!(turn.accept(GenerationEvent::stop(), true).is_err());
        turn.accept(end(), true)?;
        let reply = turn.finish(origin.clone())?;
        assert_eq!(
            reply.tool_calls().next().unwrap().function.arguments["x"],
            7
        );
        let replay = reply.message().unwrap();
        let GenerationMessage::Assistant { context, .. } = message(&replay, &origin)? else {
            unreachable!()
        };
        assert_eq!(context, Some(json!({"signature":"abc"})));
        let GenerationMessage::Assistant { context, .. } =
            message(&replay, &Origin::new("other", "fixture", "model"))?
        else {
            unreachable!()
        };
        assert_eq!(context, None);

        let mut incomplete = Turn::default();
        incomplete.accept(args(Some("lookup"), "{"), true)?;
        incomplete.accept(end(), true)?;
        assert!(incomplete.finish(origin).is_err());
        Ok(())
    }
}
