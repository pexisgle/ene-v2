//! A model provider served by a plugin process.
//!
//! Every call carries the provider id, the connection (`endpoint`,
//! `credential`, `options`) and the model, so one process can serve several
//! connections. Messages follow the familiar chat shape: `role`, text or
//! parts, `tool_calls` and `tool` results.
use super::rpc::{Peer, decode};
use crate::model::Models;
use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_rpc::Connection;
use rig_core::{
    completion::{CompletionRequest, CompletionResponse, FinishReason, Reasoning, Usage},
    message::{
        AssistantContent, DocumentSourceKind, Image, Message, MimeType as _, Origin, ToolCall,
        ToolFunction, ToolName, ToolResultContent, UserContent,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const CALL_TIMEOUT: Duration = Duration::from_secs(180);

/// The lower-case word a provider plugin reads the requested effort by; `None`
/// when the selection left the model's own default standing.
fn reasoning_effort(reasoning: Option<Reasoning>) -> Option<&'static str> {
    match reasoning? {
        Reasoning::Off => Some("off"),
        Reasoning::Effort(effort) => Some(effort.as_str()),
        _ => None,
    }
}

/// Running provider processes, one per plugin provider.
#[derive(Clone, Default)]
pub(crate) struct Processes(Arc<tokio::sync::Mutex<HashMap<(String, String), Peer>>>);

impl Processes {
    /// Stops a plugin's processes, so a changed or disabled plugin starts afresh.
    pub(crate) async fn forget(&self, plugin: &str) {
        self.0.lock().await.retain(|(id, _), _| id != plugin);
    }
}

#[derive(Clone)]
pub(crate) struct PluginProvider {
    peer: Peer,
    provider: String,
    connection: Value,
}

impl PluginProvider {
    pub(crate) async fn bind(models: &Models, connection: &Connection) -> Result<Self> {
        let installed = super::installed(&models.db, &models.state)
            .await?
            .into_iter()
            .find(|plugin| plugin.record.id == connection.plugin_id && plugin.record.enabled)
            .context("the provider's plugin is not enabled")?;
        let provider = installed
            .manifest
            .provider(&connection.provider)
            .context("the plugin no longer offers this provider")?;
        let command = provider
            .command
            .as_ref()
            .context("this provider has no command")?;
        let key = (connection.plugin_id.clone(), connection.provider.clone());
        let peer = {
            let mut running = models.processes.0.lock().await;
            match running.get(&key) {
                Some(peer) if !peer.is_closed() => peer.clone(),
                _ => {
                    let (program, args) = command.resolve(&installed.dir)?;
                    let peer = Peer::spawn(&program, &args, &installed.dir, &[])?;
                    running.insert(key, peer.clone());
                    peer
                }
            }
        };
        let options: Value =
            serde_json::from_str(connection.options_json.trim()).unwrap_or_else(|_| json!({}));
        Ok(Self {
            peer,
            provider: connection.provider.clone(),
            connection: json!({
                "endpoint": connection.endpoint,
                "credential": models.credential(connection).await?,
                "options": options,
            }),
        })
    }

    async fn call(
        &self,
        method: &str,
        mut params: Value,
        notifications: Option<mpsc::Sender<(String, Value)>>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        params["provider"] = json!(self.provider);
        params["connection"] = self.connection.clone();
        self.peer
            .call(method, params, notifications, CALL_TIMEOUT, cancel)
            .await
    }

    pub(crate) async fn models(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Listed {
            models: Vec<Named>,
        }
        #[derive(Deserialize)]
        struct Named {
            id: String,
        }
        let reply = self
            .call("models/list", json!({}), None, &CancellationToken::new())
            .await?;
        let listed: Listed = decode("models/list", reply)?;
        Ok(listed.models.into_iter().map(|model| model.id).collect())
    }

    pub(crate) async fn generate(
        &self,
        model: &str,
        request: &CompletionRequest,
        progress: Option<&mpsc::Sender<Option<String>>>,
    ) -> Result<CompletionResponse> {
        let mut messages = Vec::new();
        for message in request.chat_history.iter() {
            append(&mut messages, message)?;
        }
        let tools: Vec<_> = request
            .tools
            .iter()
            .map(|tool| {
                json!({"name": tool.name.to_string(), "description": tool.description,
                    "parameters": tool.parameters})
            })
            .collect();
        let mut params = json!({"model": model, "messages": messages, "tools": tools,
            "max_tokens": request.max_tokens});
        if let Some(effort) = reasoning_effort(request.options.reasoning) {
            params["reasoning_effort"] = json!(effort);
        }
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let (send, mut deltas) = mpsc::channel(32);
        let call = self.call("generate", params, Some(send), &cancel);
        tokio::pin!(call);
        let reply = loop {
            tokio::select! {
                reply = &mut call => break reply?,
                Some((_, delta)) = deltas.recv() => {
                    if let (Some(progress), Some(text)) = (progress, delta["text"].as_str()) {
                        let _closed = progress.send(Some(text.to_owned())).await;
                    }
                }
            }
        };
        turn(decode("generate", reply)?, model)
    }

    /// One sentence of speech as 16-bit mono PCM and its rate.
    pub(crate) async fn synthesize(
        &self,
        model: &str,
        voice: &str,
        text: &str,
        tuning: &crate::voice::Tuning,
        cancel: &CancellationToken,
    ) -> Result<(Vec<u8>, u32)> {
        #[derive(Deserialize)]
        struct Audio {
            audio: String,
        }
        let reply = self
            .call(
                "synthesize",
                json!({"model": model, "voice": voice, "text": text, "speed": tuning.speed,
                    "pitch": tuning.pitch, "style": tuning.style}),
                None,
                cancel,
            )
            .await?;
        let Audio { audio } = decode("synthesize", reply)?;
        tokio::task::spawn_blocking(move || crate::voice::wav::decode_wav(&STANDARD.decode(audio)?))
            .await?
    }

    pub(crate) async fn transcribe(
        &self,
        model: &str,
        wav: Vec<u8>,
        language: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct Text {
            text: String,
        }
        let audio = tokio::task::spawn_blocking(move || STANDARD.encode(wav)).await?;
        let reply = self
            .call(
                "transcribe",
                json!({"model": model, "audio": audio, "language": language}),
                None,
                cancel,
            )
            .await?;
        Ok(decode::<Text>("transcribe", reply)?.text)
    }

    pub(crate) async fn embed(
        &self,
        model: &str,
        inputs: Vec<String>,
        dimensions: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>> {
        #[derive(Deserialize)]
        struct Vectors {
            vectors: Vec<Vec<f64>>,
        }
        let reply = self
            .call(
                "embed",
                json!({"model": model, "inputs": inputs, "dimensions": dimensions}),
                None,
                cancel,
            )
            .await?;
        Ok(decode::<Vectors>("embed", reply)?.vectors)
    }
}

/// Appends one history message in chat shape; a user turn holding tool
/// results becomes one `tool` message per result.
fn append(messages: &mut Vec<Value>, message: &Message) -> Result<()> {
    match message {
        Message::System { content } => messages.push(json!({"role": "system", "content": content})),
        Message::User { content } => {
            let mut parts = Vec::new();
            for part in content.iter() {
                match part {
                    UserContent::Text(text) => {
                        parts.push(json!({"type": "text", "text": text.text}))
                    }
                    UserContent::Image(value) => parts.push(image(value)?),
                    UserContent::ToolResult(result) => {
                        let text = result
                            .content
                            .iter()
                            .map(|part| match part {
                                ToolResultContent::Text(text) => text.text.clone(),
                                ToolResultContent::Json { value } => value.to_string(),
                                ToolResultContent::Image(_) => "[image]".to_owned(),
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        messages.push(
                            json!({"role": "tool", "tool_call_id": result.call.to_string(),
                            "name": result.name.to_string(), "is_error": result.is_error,
                            "content": text}),
                        );
                    }
                    _ => bail!("unsupported generation input"),
                }
            }
            if !parts.is_empty() {
                messages.push(json!({"role": "user", "content": parts}));
            }
        }
        Message::Assistant(turn) => {
            let mut text = String::new();
            let mut calls = Vec::new();
            for part in &turn.content {
                match part {
                    AssistantContent::Text(part) => text.push_str(&part.text),
                    AssistantContent::ToolCall(call) => calls.push(json!({"id": call.id.to_string(),
                        "name": call.function.name.to_string(), "arguments": call.function.arguments})),
                    _ => {}
                }
            }
            messages.push(json!({"role": "assistant", "content": text, "tool_calls": calls}));
        }
    }
    Ok(())
}

fn image(value: &Image) -> Result<Value> {
    let DocumentSourceKind::Base64(data) = &value.data else {
        bail!("unsupported image source")
    };
    let media_type = value
        .media_type
        .as_ref()
        .context("missing image type")?
        .to_mime_type();
    Ok(json!({"type": "image", "media_type": media_type, "data": data}))
}

#[derive(Deserialize)]
struct Turn {
    #[serde(default)]
    text: String,
    #[serde(default)]
    tool_calls: Vec<Call>,
    #[serde(default)]
    stop: Option<String>,
    #[serde(default)]
    usage: Option<Reported>,
}

#[derive(Deserialize)]
struct Call {
    id: String,
    name: String,
    arguments: Map<String, Value>,
}

#[derive(Default, Deserialize)]
struct Reported {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

fn turn(reply: Turn, model: &str) -> Result<CompletionResponse> {
    let mut choice = Vec::new();
    if !reply.text.is_empty() {
        choice.push(AssistantContent::text(reply.text));
    }
    let calls = !reply.tool_calls.is_empty();
    for call in reply.tool_calls {
        ensure!(
            !call.id.is_empty() && call.id.len() <= 256,
            "invalid tool call id"
        );
        choice.push(AssistantContent::ToolCall(ToolCall::from_wire(
            call.id,
            ToolFunction::new(ToolName::new(call.name)?, Value::Object(call.arguments)),
        )));
    }
    let reported = reply.usage.unwrap_or_default();
    let mut usage = Usage::default();
    usage.input_tokens = reported.input_tokens;
    usage.output_tokens = reported.output_tokens;
    usage.total_tokens = reported
        .input_tokens
        .zip(reported.output_tokens)
        .map(|(i, o)| i + o);
    let finish = match reply.stop.as_deref() {
        _ if calls => FinishReason::ToolCalls,
        Some("length") => FinishReason::Length,
        _ => FinishReason::Stop,
    };
    let origin = Origin::new("ene.plugin", "plugin", model);
    Ok(CompletionResponse::new(choice, usage, origin, Value::Null).with_finish_reason(finish))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_maps_to_chat_messages_and_back() -> Result<()> {
        let call = ToolCall::from_wire(
            "c1".to_owned(),
            ToolFunction::new(ToolName::new("lookup")?, json!({"q": "x"})),
        );
        let history = [
            Message::system("be brief"),
            Message::user("hi"),
            Message::from(vec![
                AssistantContent::text("checking"),
                AssistantContent::ToolCall(call.clone()),
            ]),
            Message::tool_result(call.id.clone(), ToolName::new("lookup")?, "found"),
        ];
        let mut messages = Vec::new();
        for message in &history {
            append(&mut messages, message)?;
        }
        let roles: Vec<_> = messages.iter().map(|m| m["role"].as_str()).collect();
        assert_eq!(
            roles,
            [
                Some("system"),
                Some("user"),
                Some("assistant"),
                Some("tool")
            ]
        );
        assert_eq!(messages[2]["tool_calls"][0]["name"], "lookup");
        assert_eq!(messages[3]["content"], "found");

        let reply = turn(
            serde_json::from_value(json!({"text": "", "tool_calls": [
                {"id": "c2", "name": "lookup", "arguments": {"q": "y"}}]}))?,
            "m",
        )?;
        assert_eq!(reply.tool_calls().count(), 1);
        Ok(())
    }
}
