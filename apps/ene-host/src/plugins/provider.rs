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
use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const CALL_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a speech session may stay open: one whole utterance, not one call.
const STREAM_TIMEOUT: Duration = Duration::from_secs(600);
/// How many clauses the host hands the child before it waits for it.
const TEXT_DEPTH: usize = 8;
/// How many notifications the child may queue before the host reads one.
const NOTES_DEPTH: usize = 8;
/// How many pieces of audio playback may fall behind by.
const AUDIO_DEPTH: usize = 4;
/// Encoded audio larger than this is decoded off the async runtime.
const LARGE_AUDIO: usize = 64 * 1024;
/// The notification a session's audio arrives in.
const AUDIO_NOTE: &str = "synthesize/audio";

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
    /// Whether the command speaks through `synthesize/open` sessions.
    streaming_tts: bool,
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
            streaming_tts: provider.streaming_tts,
        })
    }

    /// Whether the command takes an utterance as a session of clauses.
    pub(crate) fn streams_speech(&self) -> bool {
        self.streaming_tts
    }

    /// The provider and connection every call of this process carries.
    fn common(&self, mut params: Value) -> Value {
        params["provider"] = json!(self.provider);
        params["connection"] = self.connection.clone();
        params
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        notifications: Option<mpsc::Sender<(String, Value)>>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.peer
            .call(
                method,
                self.common(params),
                notifications,
                CALL_TIMEOUT,
                cancel,
            )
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

    /// Opens the session one utterance speaks through: clauses go in as they
    /// are written, and the audio the child sends comes back as it arrives.
    ///
    /// The request stays open for the whole utterance and is only answered once
    /// the host has ended it, so a sentence costs no round-trip of its own.
    pub(crate) async fn open_speech(
        &self,
        model: &str,
        voice: &str,
        tuning: &crate::voice::Tuning,
        cancel: &CancellationToken,
    ) -> Result<SpeechStream> {
        ensure!(self.streaming_tts, "this provider does not stream speech");
        let params = self.common(
            json!({"model": model, "voice": voice, "speed": tuning.speed,
            "pitch": tuning.pitch, "style": tuning.style}),
        );
        let (notes, incoming) = mpsc::channel(NOTES_DEPTH);
        let (id, answer) = self
            .peer
            .start_call(
                "synthesize/open",
                params,
                Some(notes),
                STREAM_TIMEOUT,
                cancel.clone(),
            )
            .await?;
        let (input, texts) = mpsc::channel(TEXT_DEPTH);
        let (sounds, audio) = mpsc::channel(AUDIO_DEPTH);
        // The session ends when the utterance does, whichever side notices it
        // first: the clauses stopping, the child answering, or an error.
        let closing = CancellationToken::new();
        // Clauses reach the child as they are queued; a closed sender is what
        // ends the utterance.
        drop(tokio::spawn(forward_text(
            self.peer.clone(),
            id,
            texts,
            closing.clone(),
        )));
        drop(tokio::spawn(collect_audio(
            incoming,
            Box::pin(answer),
            sounds,
            closing,
        )));
        Ok(SpeechStream { input, audio })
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

/// A provider's streaming speech session: clauses in, PCM out.
pub(crate) struct SpeechStream {
    /// The utterance's clauses, in the order they are written. Dropping it ends
    /// the utterance.
    pub(crate) input: mpsc::Sender<String>,
    /// The child's audio as it arrives, as 16-bit mono PCM and its rate.
    pub(crate) audio: mpsc::Receiver<Result<(Vec<u8>, u32)>>,
}

/// Sends the utterance's clauses to the child, and ends it once they stop.
async fn forward_text(
    peer: Peer,
    request: u64,
    mut texts: mpsc::Receiver<String>,
    closing: CancellationToken,
) {
    loop {
        let text = tokio::select! {
            biased;
            () = closing.cancelled() => break,
            text = texts.recv() => text,
        };
        let sent = match text {
            Some(text) => {
                peer.notify("synthesize/text", json!({"request": request, "text": text}))
                    .await
            }
            // The utterance said everything it had to say.
            None => {
                let _ended = peer
                    .notify("synthesize/end", json!({"request": request}))
                    .await;
                break;
            }
        };
        if sent.is_err() {
            break;
        }
    }
}

/// Hands the child's audio to playback, and closes the stream once it answers.
///
/// The request's own result says the child has sent all the audio it will: an
/// error there reaches playback as the utterance's last piece, so a session
/// that never started stops the utterance instead of leaving it waiting.
async fn collect_audio(
    mut incoming: mpsc::Receiver<(String, Value)>,
    mut answer: Pin<Box<dyn Future<Output = Result<Value>> + Send>>,
    sounds: mpsc::Sender<Result<(Vec<u8>, u32)>>,
    closing: CancellationToken,
) {
    let mut budget = 0;
    let mut outcome = loop {
        tokio::select! {
            () = closing.cancelled() => break Ok(()),
            reply = &mut answer => break reply.map(drop),
            note = incoming.recv() => {
                let Some((method, params)) = note else { break Ok(()) };
                if let Err(error) = pass_audio(&method, &params, &sounds, &mut budget).await {
                    break Err(error);
                }
            }
        }
    };
    if outcome.is_ok() {
        // Everything the child sent before its answer still belongs to the
        // utterance, so it is read out before the stream closes.
        while let Ok((method, params)) = incoming.try_recv() {
            if let Err(error) = pass_audio(&method, &params, &sounds, &mut budget).await {
                outcome = Err(error);
                break;
            }
        }
    }
    if let Err(error) = outcome {
        let _closed = sounds.send(Err(error)).await;
    }
    // A finished session says nothing more.
    closing.cancel();
}

/// Validates one notification from a session and passes its audio on.
async fn pass_audio(
    method: &str,
    params: &Value,
    sounds: &mpsc::Sender<Result<(Vec<u8>, u32)>>,
    budget: &mut usize,
) -> Result<()> {
    if method != AUDIO_NOTE {
        return Ok(());
    }
    let (pcm, rate) = audio_part(params).await?;
    *budget += pcm.len();
    ensure!(
        *budget <= crate::voice::MAX_AUDIO,
        "speech exceeds audio budget"
    );
    // A playback that already stopped needs nothing more.
    let _closed = sounds.send(Ok((pcm, rate))).await;
    Ok(())
}

/// The 16-bit mono PCM one audio notification carries, and its rate.
async fn audio_part(params: &Value) -> Result<(Vec<u8>, u32)> {
    let encoded = params
        .get("pcm")
        .and_then(Value::as_str)
        .context("the plugin sent no audio")?;
    let rate = params
        .get("rate")
        .and_then(Value::as_u64)
        .and_then(|rate| u32::try_from(rate).ok())
        .filter(|rate| (8000..=192_000).contains(rate))
        .context("the plugin sent an unsupported sample rate")?;
    // A long piece is decoded off the async runtime, where it would otherwise
    // hold up every other speech task.
    let pcm = if encoded.len() > LARGE_AUDIO {
        let encoded = encoded.to_owned();
        tokio::task::spawn_blocking(move || STANDARD.decode(encoded)).await?
    } else {
        STANDARD.decode(encoded)
    }?;
    ensure!(
        pcm.len().is_multiple_of(2),
        "the plugin ended its audio inside a sample"
    );
    Ok((pcm, rate))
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

#[cfg(test)]
mod stream_tests {
    use super::*;

    /// The interpreter this platform provides, or `None` when the machine has
    /// no Python for a scripted plugin child.
    fn python() -> Option<&'static str> {
        let program = if cfg!(windows) { "python" } else { "python3" };
        let ready = std::process::Command::new(program)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success());
        ready.then_some(program)
    }

    /// A plugin whose `tts` provider is a script that answers one clause per
    /// `synthesize/text` with audio of its own, and the request itself once the
    /// host ends the utterance.
    async fn streaming_provider(
        state: &std::path::Path,
        python: &str,
        streaming: bool,
    ) -> Result<PluginProvider> {
        let dir = state.join("plugins/acme");
        std::fs::create_dir_all(&dir)?;
        let script = r#"import base64, json, sys
opened = None
said = 0
for line in sys.stdin:
    message = json.loads(line)
    name = message.get("method")
    if name == "synthesize/open":
        opened = message["id"]
    elif name == "synthesize/text":
        said += 1
        pcm = base64.b64encode(bytes([1, 0, 2, 0]) if said == 1 else bytes([3, 0])).decode()
        print(json.dumps({"jsonrpc": "2.0", "method": "synthesize/audio",
            "params": {"request": opened, "pcm": pcm, "rate": 24000}}), flush=True)
    elif name == "synthesize/end":
        print(json.dumps({"jsonrpc": "2.0", "id": opened, "result": {}}), flush=True)
"#;
        let manifest = json!({"id": "acme", "name": "Acme", "providers": [{
            "id": "acme-tts", "name": "Acme speech", "kinds": ["tts"],
            "command": [python, "-u", "-c", script], "streaming_tts": streaming}]});
        std::fs::write(dir.join("plugin.json"), serde_json::to_string(&manifest)?)?;
        let db = crate::store::open(state).await?;
        super::super::sync(&db, state).await?;
        sqlx::query(
            "UPDATE records SET body=json_set(body,'$.enabled',json('true')) WHERE kind='plugin'",
        )
        .execute(&db)
        .await?;
        let models = Models::new(db, state.to_owned())?;
        let connection = Connection {
            id: "acme-tts".into(),
            name: "Acme".into(),
            adapter: "plugin".into(),
            plugin_id: "acme".into(),
            provider: "acme-tts".into(),
            enabled: true,
            kind: ene_rpc::ProviderKind::Model.into(),
            ..Default::default()
        };
        PluginProvider::bind(&models, &connection).await
    }

    #[tokio::test]
    async fn a_session_takes_clauses_and_answers_audio_before_it_ends() -> Result<()> {
        let Some(python) = python() else {
            eprintln!("skipped: no Python interpreter for a scripted plugin child");
            return Ok(());
        };
        let state = tempfile::tempdir()?;
        let provider = streaming_provider(state.path(), python, true).await?;
        assert!(
            provider.streams_speech(),
            "the provider declares its session"
        );
        let mut stream = provider
            .open_speech(
                "fixture",
                "fixture-voice",
                &crate::voice::Tuning::default(),
                &CancellationToken::new(),
            )
            .await?;
        stream.input.send("一つ目".into()).await?;
        // The first clause's audio arrives while the utterance is still open.
        let first = tokio::time::timeout(Duration::from_secs(10), stream.audio.recv())
            .await?
            .context("no audio")??;
        assert_eq!(first, (vec![1, 0, 2, 0], 24_000));
        stream.input.send("二つ目".into()).await?;
        let second = tokio::time::timeout(Duration::from_secs(10), stream.audio.recv())
            .await?
            .context("no second audio")??;
        assert_eq!(
            second,
            (vec![3, 0], 24_000),
            "the clauses came out of order"
        );
        // The utterance ends with its clauses, and the open request answers.
        drop(stream.input);
        let rest = tokio::time::timeout(Duration::from_secs(10), stream.audio.recv()).await?;
        assert!(rest.is_none(), "the session never ended: {rest:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_provider_without_the_flag_opens_no_session() -> Result<()> {
        let Some(python) = python() else {
            eprintln!("skipped: no Python interpreter for a scripted plugin child");
            return Ok(());
        };
        let state = tempfile::tempdir()?;
        let provider = streaming_provider(state.path(), python, false).await?;
        assert!(!provider.streams_speech());
        let opened = provider
            .open_speech(
                "fixture",
                "fixture-voice",
                &crate::voice::Tuning::default(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            opened.is_err(),
            "a provider without the flag has no session"
        );
        Ok(())
    }
}
