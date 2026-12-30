#![forbid(unsafe_code)]

//! The connection one call travels on, and the four modality calls.
//!
//! A [`Connection`] resolves one `ProviderConnectionConfig` into a base URL,
//! an authenticated HTTP client and, for the API families Rig speaks, a
//! `ProviderConfig`. Every error a call returns passes through
//! [`Connection::sanitize`], so an API key never reaches a message.

use crate::adapters::{self, AdapterSpec, Family};
use anyhow::{Result, anyhow, ensure};
use ene_domain::types::{Modality, ToolDef};
use ene_plugin_abi::host::{LanguageDeltaSink, ProviderProbeResult};
use ene_plugin_abi::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, FinishReason,
    LanguageDelta, LanguageRequest, LanguageResponse, Message, ProviderConnectionConfig,
    ProviderError, ProviderErrorKind, ProviderModelInfo, StreamEvent, SttRequest, SttResponse,
    TokenUsage, ToolDefinition, ToolName, TtsRequest, TtsResponse, Usage,
};
use futures_util::StreamExt as _;
use rig_core::audio_generation::AudioGenerationRequestBuilder;
use rig_core::catalog::ModelFacts;
use rig_core::completion::{CachePoint, CompletionRequest, CompletionResponse};
use rig_core::http_client::DynHttpClient;
use rig_core::providers::anthropic::AnthropicConfig;
use rig_core::providers::gemini::GeminiConfig;
use rig_core::providers::openai::wire::{Auth, Dialect, DimensionsField, OPENROUTER, Quirks};
use rig_core::providers::openai::{OpenAIConfig, Route};
use rig_core::providers::registry::ProviderConfig;
use rig_core::schemars::Schema;
use rig_core::streaming::Item;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// The key a keyless connection's Rig configuration carries: with
/// `Auth::OptionalBearer` Rig sends no header at all for it.
const NO_KEY: &str = "";
/// The voice an OpenAI-shaped speech request takes when none is named.
const DEFAULT_VOICE: &str = "alloy";
/// The voice Gemini speaks in when the request names none.
const GEMINI_VOICE: &str = "Kore";
/// The style a VOICEVOX engine speaks in when the request names none.
const DEFAULT_SPEAKER: &str = "3";
/// The rate raw PCM answers are read at when they carry no WAV header.
const RAW_PCM_RATE: u32 = 24_000;
/// The most one answer's body may carry, in bytes.
const MAX_BODY: usize = 32 * 1024 * 1024;
/// The bytes that precede the samples of a canonical WAV: the RIFF header,
/// the `fmt ` chunk and the `data` chunk's own header.
const WAV_HEADER: usize = 44;

/// One resolved connection: where it reaches, how it authenticates, and the
/// Rig configuration its family speaks.
pub(crate) struct Connection {
    pub(crate) spec: &'static AdapterSpec,
    base: String,
    /// The key, kept only so errors can be scrubbed of it.
    key: Option<String>,
    http: reqwest::Client,
    rig: DynHttpClient,
    config: Option<ProviderConfig>,
    /// The path a transcription is posted to, under the base URL.
    transcribe_path: String,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("adapter", &self.spec.id)
            .field("base", &self.base)
            .field("has_key", &self.key.is_some())
            .field("transcribe_path", &self.transcribe_path)
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Resolves `connection` into a ready-to-call connection.
    pub(crate) fn new(connection: &ProviderConnectionConfig) -> Result<Self> {
        let spec = adapters::find(&connection.adapter)
            .ok_or_else(|| anyhow!("unknown provider adapter '{}'", connection.adapter))?;
        let base = adapters::resolve_base(spec, connection)?;
        let key = adapters::api_key(connection).map(str::to_owned);
        ensure!(
            !spec.key_required || key.is_some(),
            "the '{}' adapter requires an API key",
            spec.id
        );
        let mut headers = http::HeaderMap::new();
        if let Some((name, value)) = adapters::auth_header(spec, key.as_deref())? {
            headers.insert(name, value);
        }
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .map_err(|_| anyhow!("the HTTP client could not be built"))?;
        let rig = DynHttpClient::new(rig_reqwest::ReqwestClient::from(http.clone()));
        let config = provider_config(spec, &base, key.as_deref(), connection);
        let transcribe_path = match spec.family {
            Family::RawStt => adapters::setting(connection, "path")
                .unwrap_or("/asr")
                .to_owned(),
            _ => "/audio/transcriptions".to_owned(),
        };
        Ok(Self {
            spec,
            base,
            key,
            http,
            rig,
            config,
            transcribe_path,
        })
    }

    /// An error whose text never carries the connection's API key.
    fn sanitize(&self, error: impl std::fmt::Display) -> anyhow::Error {
        sanitize(error, self.key.as_deref())
    }

    /// Whether the adapter serves the modality a call asks for.
    fn require(&self, modality: Modality, name: &str) -> Result<(), ProviderError> {
        if adapters::serves(self.spec, modality) {
            return Ok(());
        }
        Err(ProviderError::new(
            ProviderErrorKind::UnsupportedInput,
            format!("the '{}' adapter does not serve {name}", self.spec.id),
        ))
    }

    /// The Rig configuration, when the family speaks one.
    fn rig_config(&self) -> Result<&ProviderConfig> {
        self.config
            .as_ref()
            .ok_or_else(|| anyhow!("the '{}' adapter speaks no completion API", self.spec.id))
    }

    /// One Rig failure as a typed refusal.
    ///
    /// Rig has already classified the reply: its own overflow verdict wins,
    /// and the reply carries the status and the wait it asked for. Rig's
    /// message is never reused, because the provider's body travels in it.
    fn rig_failure(&self, error: &rig_core::error::ProviderError) -> ProviderError {
        let report = error.report();
        let status = report
            .provider_response_status()
            .map(|status| status.as_u16());
        let kind = if report.is_context_overflow() {
            ProviderErrorKind::ContextOverflow
        } else {
            match status {
                Some(status) => status_kind(status),
                // No reply arrived: the transport failed, took too long, or
                // the stream stalled or ended before the provider's own end.
                None if matches!(
                    error,
                    rig_core::error::ProviderError::Http(_)
                        | rig_core::error::ProviderError::Stalled(_)
                        | rig_core::error::ProviderError::Truncated
                ) =>
                {
                    ProviderErrorKind::Unreachable
                }
                None => ProviderErrorKind::Other,
            }
        };
        let message = match status {
            Some(status) => format!("the provider answered HTTP {status}"),
            None => self.sanitize(error).to_string(),
        };
        failure(kind, message, report.retry_after(SystemTime::now()))
    }
}

/// One typed failure, saying the wait a rate limit asked for and only that.
fn failure(
    kind: ProviderErrorKind,
    message: String,
    retry_after: Option<Duration>,
) -> ProviderError {
    ProviderError {
        kind,
        message,
        retry_after_ms: match kind {
            ProviderErrorKind::RateLimited => retry_after.map(|wait| wait.as_millis() as u64),
            _ => None,
        },
    }
}

/// The kind one HTTP status names: an overflow before anything else, then a
/// rejected key, a busy provider and an unreachable one.
fn status_kind(status: u16) -> ProviderErrorKind {
    match status {
        413 => ProviderErrorKind::ContextOverflow,
        401 | 403 => ProviderErrorKind::Auth,
        429 | 503 | 529 => ProviderErrorKind::RateLimited,
        408 | 504 => ProviderErrorKind::Unreachable,
        _ => ProviderErrorKind::Other,
    }
}

/// The wait an answer asks for, when it names one in seconds.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds))
}

/// An error whose text never carries `key`.
fn sanitize(error: impl std::fmt::Display, key: Option<&str>) -> anyhow::Error {
    let message = error.to_string();
    match key {
        Some(key) if !key.is_empty() && message.contains(key) => {
            anyhow!(message.replace(key, "[redacted]"))
        }
        _ => anyhow!(message),
    }
}

/// The Rig configuration an adapter's family speaks, when it speaks one.
fn provider_config(
    spec: &AdapterSpec,
    base: &str,
    key: Option<&str>,
    connection: &ProviderConnectionConfig,
) -> Option<ProviderConfig> {
    match spec.family {
        Family::OpenAi | Family::Compatible | Family::OpenRouter | Family::Sakura => Some(
            ProviderConfig::OpenAi(openai_config(spec, base, key, connection)),
        ),
        Family::Anthropic => Some(ProviderConfig::Anthropic(
            AnthropicConfig::new(key.unwrap_or(NO_KEY)).with_base_url(base),
        )),
        Family::Gemini => Some(ProviderConfig::Gemini(
            GeminiConfig::new(key.unwrap_or(NO_KEY)).with_base_url(base),
        )),
        Family::Voicevox | Family::RawStt => None,
    }
}

/// The OpenAI-shaped configuration an adapter speaks: its dialect, base URL
/// and completion route.
fn openai_config(
    spec: &AdapterSpec,
    base: &str,
    key: Option<&str>,
    connection: &ProviderConnectionConfig,
) -> OpenAIConfig {
    let mut config = match spec.family {
        Family::OpenRouter => OpenAIConfig::with_key(&OPENROUTER, key.unwrap_or(NO_KEY)),
        Family::Sakura => {
            OpenAIConfig::with_key(&sakura_dialect(), key.unwrap_or(NO_KEY)).with_route(Route::Chat)
        }
        _ => OpenAIConfig::new(key.unwrap_or(NO_KEY)),
    };
    config = config.with_base_url(base);
    if matches!(spec.family, Family::OpenAi | Family::Compatible) {
        let route = match adapters::api_mode(spec, connection) {
            "responses" => Route::Responses,
            _ => Route::Chat,
        };
        config = config.with_route(route);
    }
    if key.is_none() {
        // A keyless compatible server gets no header at all, not a placeholder.
        config.auth = Auth::OptionalBearer;
    }
    config
}

/// Sakura's own quirks: Chat Completions only, and an embedding reply that
/// carries no usage and takes no width.
fn sakura_dialect() -> Dialect {
    let mut quirks = Quirks::openai();
    quirks.completion_route = Route::Chat;
    quirks.embedding.requires_usage = false;
    quirks.embedding.dimensions = DimensionsField::Ignored;
    Dialect::gateway(
        "sakura",
        "https://api.ai.sakura.ad.jp/v1",
        "SAKURA_AI_API_KEY",
    )
    .with_quirks(quirks)
}

/// One language call, streaming deltas to `sink` as they arrive.
///
/// The host resolves every blob reference to raw image bytes before calling
/// the provider.
pub(crate) async fn language(
    conn: &Connection,
    request: LanguageRequest,
    sink: Option<Arc<dyn LanguageDeltaSink>>,
) -> Result<LanguageResponse, ProviderError> {
    conn.require(Modality::Language, "language calls")?;
    let model = conn.rig_config()?.completion_model(
        &request.model,
        conn.rig.clone(),
        ModelFacts::default(),
    );
    let completion = completion_request(&request)?;
    let mut stream = model
        .stream(completion)
        .map_err(|error| conn.rig_failure(&error))?;
    while let Some(item) = stream.next().await {
        let item = item.map_err(|error| conn.rig_failure(&error))?;
        if let Item::Event(event) = item {
            emit_event(&event, &sink);
        }
    }
    let response = stream
        .finish()
        .await
        .map_err(|error| conn.rig_failure(&error))?;
    Ok(deliver(&response, &sink))
}

/// Pushes one streamed event into the sink, when it carries a delta.
fn emit_event(event: &StreamEvent, sink: &Option<Arc<dyn LanguageDeltaSink>>) {
    let Some(sink) = sink else { return };
    match event {
        StreamEvent::Text { text, .. } => {
            sink.on_delta(LanguageDelta::Text { text: text.clone() });
        }
        StreamEvent::Reasoning { text, .. } => {
            sink.on_delta(LanguageDelta::Reasoning { text: text.clone() });
        }
        // A call streams its arguments as fragments, so its delta is the
        // finished call, with the provider item it was decoded from.
        StreamEvent::End {
            content: AssistantContent::ToolCall(call),
            ..
        } => {
            sink.on_delta(LanguageDelta::ToolCall { call: call.clone() });
        }
        _ => {}
    }
}

/// The collected answer of a finished call, with its last deltas emitted.
///
/// The turn is the response's own: its blocks in provider order, each
/// keeping the provider item it was decoded from, and its `origin`, so the
/// next call on the same provider and model replays a reasoning signature
/// verbatim.
fn deliver(
    response: &CompletionResponse,
    sink: &Option<Arc<dyn LanguageDeltaSink>>,
) -> LanguageResponse {
    let message = AssistantMessage::new(response.choice.clone())
        .with_origin(Some(response.origin.clone()))
        .with_stop(Some(response.stop()));
    let usage = token_usage(&response.usage);
    let (finish_reason, raw_finish_reason) = finish_reasons(response);
    if let Some(sink) = sink {
        if let Some(usage) = &usage {
            sink.on_delta(LanguageDelta::Usage {
                usage: usage.clone(),
            });
        }
        sink.on_delta(LanguageDelta::Done {
            finish_reason: finish_reason.clone(),
            raw_finish_reason: raw_finish_reason.clone(),
        });
    }
    LanguageResponse {
        message,
        usage,
        finish_reason,
        raw_finish_reason,
    }
}

/// Why the call ended, as Rig normalized it, and the provider's own
/// spelling when the reason is outside Rig's vocabulary. A call the caller
/// aborted or the provider failed reports no finish reason: how it ended
/// lives in the turn's `stop`.
fn finish_reasons(response: &CompletionResponse) -> (Option<FinishReason>, Option<String>) {
    if response.aborted.is_some() || response.error.is_some() {
        return (None, None);
    }
    match response.finish_reason() {
        Some(FinishReason::Other(raw)) => (Some(FinishReason::Other(raw.clone())), Some(raw)),
        reason => (reason, None),
    }
}

/// The usage a Rig answer reported, when it reported any.
fn token_usage(usage: &Usage) -> Option<TokenUsage> {
    let reported =
        usage.input_tokens.is_some() || usage.output_tokens.is_some() || usage.cost.is_some();
    reported.then(|| TokenUsage {
        input_tokens: usage.input_tokens.unwrap_or(0),
        cached_input_tokens: usage.cached_input_tokens.unwrap_or(0),
        output_tokens: usage.output_tokens.unwrap_or(0),
        cost_usd: usage.cost.as_ref().map(|cost| cost.total),
        cost_is_estimate: usage.cost.as_ref().is_some_and(|cost| !cost.is_complete()),
    })
}

/// The completion request a language request maps to.
///
/// The messages are Rig's own, so a past assistant turn goes back exactly
/// as the provider produced it: its `origin` and every block's provider
/// item included, which is what lets the same provider and model replay a
/// reasoning signature verbatim.
fn completion_request(request: &LanguageRequest) -> Result<CompletionRequest> {
    let (last, rest) = request
        .messages
        .split_last()
        .ok_or_else(|| anyhow!("a language request needs at least one message"))?;
    let mut completion = CompletionRequest::new(last.clone()).messages(rest.iter().cloned());
    for tool in &request.tools {
        completion = completion.tool(tool_definition(tool)?);
    }
    // The choice never thins the tool list: `none` keeps the tools in
    // place and only forbids calling them.
    completion = completion.tool_choice(request.tool_choice.clone());
    if let Some(effort) = request.reasoning {
        completion = completion.reasoning(effort);
    }
    // The reasoning parts of the history stay reasoning where the target
    // reads them, instead of flattening into plain text.
    completion.foreign_reasoning = true;
    completion.max_tokens = request.max_tokens.map(u64::from);
    completion.temperature = request.temperature.map(f64::from);
    completion.output_schema = output_schema(request)?;
    if let Some(end) = request.cache_prefix_end {
        let clamped = end.min(request.messages.len().saturating_sub(1));
        let non_system = request
            .messages
            .iter()
            .take(clamped + 1)
            .filter(|message| !matches!(message, Message::System { .. }))
            .count();
        completion.cache_points.push(if non_system == 0 {
            CachePoint::System
        } else {
            CachePoint::Messages(non_system)
        });
    }
    Ok(completion)
}

/// The structured-output schema a language request asks for, as the schema
/// Rig constrains the answer to. A value that is not a JSON Schema (an
/// object or a boolean) fails the call with a clear error rather than
/// reaching a provider.
fn output_schema(request: &LanguageRequest) -> Result<Option<Schema>> {
    request
        .output_schema
        .clone()
        .map(Schema::try_from)
        .transpose()
        .map_err(|error| anyhow!("the output schema is not a valid JSON Schema: {error}"))
}

/// One ABI tool definition as a Rig tool definition.
fn tool_definition(tool: &ToolDef) -> Result<ToolDefinition> {
    Ok(ToolDefinition::new(
        ToolName::new(tool.name.clone())?,
        tool.description.clone(),
        tool.input_schema.clone(),
    ))
}

/// One embedding call. The vector space is named by the adapter, endpoint
/// and model, never by the connection or its key.
pub(crate) async fn embedding(
    conn: &Connection,
    request: EmbeddingRequest,
) -> Result<EmbeddingResponse, ProviderError> {
    conn.require(Modality::Embedding, "embeddings")?;
    let model = match conn.rig_config()? {
        ProviderConfig::OpenAi(config) => config
            .clone()
            .connect(conn.rig.clone())
            .embedding(&request.model, None)
            .erase(),
        ProviderConfig::Gemini(config) => config
            .clone()
            .connect(conn.rig.clone())
            .embedding(&request.model, None)
            .erase(),
        ProviderConfig::Anthropic(_) => {
            return Err(ProviderError::new(
                ProviderErrorKind::UnsupportedInput,
                "the 'anthropic' adapter does not serve embeddings",
            ));
        }
    };
    let response = model
        .call(request.input.clone())
        .await
        .map_err(|error| conn.rig_failure(&error))?;
    let vectors = response
        .embeddings
        .iter()
        .map(|embedding| embedding.vec.iter().map(|value| *value as f32).collect())
        .collect();
    Ok(EmbeddingResponse {
        vectors,
        space_id: adapters::space_id(conn.spec, &conn.base, &request.model),
        usage: token_usage(&response.usage),
    })
}

/// The models one connection offers.
pub(crate) async fn list_models(
    conn: &Connection,
) -> Result<Vec<ProviderModelInfo>, ProviderError> {
    match conn.spec.family {
        Family::OpenAi | Family::Compatible | Family::OpenRouter | Family::Sakura => {
            openai_models(conn).await
        }
        Family::Anthropic => anthropic_models(conn).await,
        Family::Gemini => gemini_models(conn).await,
        Family::Voicevox => voicevox_models(conn).await,
        Family::RawStt => Err(ProviderError::new(
            ProviderErrorKind::UnsupportedInput,
            "the 'raw_stt' adapter does not list models",
        )),
    }
}

/// Checks that one connection answers, and what it offers.
pub(crate) async fn probe(conn: &Connection) -> ProviderProbeResult {
    match probe_models(conn).await {
        Ok(models) => ProviderProbeResult {
            reachable: true,
            detail: None,
            models,
        },
        Err(error) => ProviderProbeResult {
            reachable: false,
            detail: Some(conn.sanitize(format!("{error:#}")).to_string()),
            models: Vec::new(),
        },
    }
}

/// What a probe lists: a raw endpoint lists nothing, so any answer but a
/// server error proves it is there.
async fn probe_models(conn: &Connection) -> Result<Vec<ProviderModelInfo>> {
    if conn.spec.family == Family::RawStt {
        let response = conn
            .http
            .get(conn.base.as_str())
            .send()
            .await
            .map_err(|error| conn.sanitize(error))?;
        ensure!(
            !response.status().is_server_error(),
            "the provider answered HTTP {}",
            response.status()
        );
        return Ok(Vec::new());
    }
    Ok(list_models(conn).await?)
}

/// The models an OpenAI-shaped server lists at `/models`.
async fn openai_models(conn: &Connection) -> Result<Vec<ProviderModelInfo>, ProviderError> {
    let json = get_json(conn, format!("{}/models", conn.base)).await?;
    Ok(listed(conn.spec, &json, "data", |entry| {
        let id = entry.get("id").and_then(Value::as_str)?;
        let declared_images = entry
            .pointer("/architecture/input_modalities")
            .and_then(Value::as_array)
            .map(|modalities| modalities.iter().any(|item| item.as_str() == Some("image")));
        Some((id, id, declared_images))
    }))
}

/// The models Anthropic lists at `/v1/models`.
async fn anthropic_models(conn: &Connection) -> Result<Vec<ProviderModelInfo>, ProviderError> {
    let json = get_json(conn, format!("{}/v1/models", conn.base)).await?;
    Ok(listed(conn.spec, &json, "data", |entry| {
        let id = entry.get("id").and_then(Value::as_str)?;
        let label = entry
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(id);
        Some((id, label, None))
    }))
}

/// The models Gemini lists at `/v1beta/models`.
async fn gemini_models(conn: &Connection) -> Result<Vec<ProviderModelInfo>, ProviderError> {
    let json = get_json(conn, format!("{}/v1beta/models", conn.base)).await?;
    Ok(listed(conn.spec, &json, "models", |entry| {
        let name = entry.get("name").and_then(Value::as_str)?;
        let id = name.strip_prefix("models/").unwrap_or(name);
        let label = entry
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or(id);
        Some((id, label, None))
    }))
}

/// The entries of a listing answer, as models with the adapter's
/// modalities.
fn listed<'a>(
    spec: &AdapterSpec,
    json: &'a Value,
    key: &str,
    entry: impl Fn(&'a Value) -> Option<(&'a str, &'a str, Option<bool>)>,
) -> Vec<ProviderModelInfo> {
    json.get(key)
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |entries| {
            entries
                .iter()
                .filter_map(entry)
                .map(|(id, label, declared_images)| model_info(spec, id, label, declared_images))
                .collect()
        })
}

/// A VOICEVOX engine offers one speech model, proved reachable by its
/// speaker list.
async fn voicevox_models(conn: &Connection) -> Result<Vec<ProviderModelInfo>, ProviderError> {
    let _speakers = get_json(conn, format!("{}/speakers", conn.base)).await?;
    Ok(vec![model_info(
        conn.spec,
        "voicevox",
        "VOICEVOX",
        Some(false),
    )])
}

/// One listed model, with the adapter's modalities.
fn model_info(
    spec: &AdapterSpec,
    id: &str,
    label: &str,
    declared_images: Option<bool>,
) -> ProviderModelInfo {
    let lower = id.to_ascii_lowercase();
    let non_vision_model = lower.contains("embedding")
        || lower.contains("whisper")
        || lower.contains("tts")
        || lower.contains("audio");
    let supports_images = declared_images
        .unwrap_or_else(|| spec.modalities.contains(&Modality::Language) && !non_vision_model);
    ProviderModelInfo {
        id: id.to_owned(),
        label: label.to_owned(),
        modalities: spec.modalities.to_vec(),
        context_length: None,
        max_output_tokens: None,
        supports_images,
        supports_tools: spec.modalities.contains(&Modality::Language),
    }
}

/// One speech-to-text call over 16 kHz mono PCM.
pub(crate) async fn stt(
    conn: &Connection,
    request: SttRequest,
) -> Result<SttResponse, ProviderError> {
    conn.require(Modality::Stt, "speech to text")?;
    match conn.spec.family {
        Family::OpenAi
        | Family::Compatible
        | Family::OpenRouter
        | Family::Sakura
        | Family::RawStt => transcribe(conn, &request).await,
        _ => Err(ProviderError::new(
            ProviderErrorKind::UnsupportedInput,
            format!(
                "the '{}' adapter does not serve speech to text",
                conn.spec.id
            ),
        )),
    }
}

/// Posts one recording as a WAV multipart form and reads the transcript.
async fn transcribe(conn: &Connection, request: &SttRequest) -> Result<SttResponse, ProviderError> {
    let wav = encode_wav(request.sample_rate, &request.pcm_s16le);
    let mut form = reqwest::multipart::Form::new()
        .text("model", request.model.clone())
        .text("response_format", "json")
        .part(
            "file",
            reqwest::multipart::Part::bytes(wav)
                .file_name("input.wav")
                .mime_str("audio/wav")
                .map_err(|_| anyhow!("the WAV media type could not be built"))?,
        );
    if let Some(language) = &request.language {
        form = form.text("language", language.clone());
    }
    let url = format!("{}{}", conn.base, conn.transcribe_path);
    let response = send(conn, conn.http.post(url).multipart(form)).await?;
    let json = read_json(response).await?;
    let text = json
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    Ok(SttResponse {
        text,
        duration_seconds: duration(request),
    })
}

/// How long a recording runs, in seconds.
fn duration(request: &SttRequest) -> f64 {
    if request.sample_rate == 0 {
        return 0.0;
    }
    (request.pcm_s16le.len() / 2) as f64 / f64::from(request.sample_rate)
}

/// One text-to-speech call, answering mono PCM.
pub(crate) async fn tts(
    conn: &Connection,
    request: TtsRequest,
) -> Result<TtsResponse, ProviderError> {
    conn.require(Modality::Tts, "speech synthesis")?;
    let (pcm, sample_rate) = match conn.spec.family {
        Family::OpenAi | Family::Compatible | Family::OpenRouter | Family::Sakura => {
            openai_speech(conn, &request).await?
        }
        Family::Gemini => gemini_speech(conn, &request).await?,
        Family::Voicevox => voicevox_speech(conn, &request).await?,
        _ => {
            return Err(ProviderError::new(
                ProviderErrorKind::UnsupportedInput,
                format!(
                    "the '{}' adapter does not serve speech synthesis",
                    conn.spec.id
                ),
            ));
        }
    };
    Ok(TtsResponse {
        pcm_s16le: pcm,
        sample_rate,
        characters: request.text.chars().count() as u64,
    })
}

/// One speech call on an OpenAI-shaped server, answered as raw PCM or WAV.
async fn openai_speech(
    conn: &Connection,
    request: &TtsRequest,
) -> Result<(Vec<u8>, u32), ProviderError> {
    let body = serde_json::json!({
        "model": request.model,
        "input": request.text,
        "voice": voice_setting(request, "voice").as_deref().unwrap_or(DEFAULT_VOICE),
        "response_format": "pcm",
    });
    let response = send(
        conn,
        post_json(conn, format!("{}/audio/speech", conn.base), &body)?,
    )
    .await?;
    let bytes = read_bytes(response).await?;
    Ok(pcm_of(&bytes))
}

/// One speech call on Gemini, which answers a whole clip as a WAV.
async fn gemini_speech(
    conn: &Connection,
    request: &TtsRequest,
) -> Result<(Vec<u8>, u32), ProviderError> {
    let ProviderConfig::Gemini(config) = conn.rig_config()? else {
        return Err(anyhow!("the adapter speaks no Gemini API").into());
    };
    let voice = voice_setting(request, "voice")
        .as_deref()
        .unwrap_or(GEMINI_VOICE)
        .to_owned();
    let speech = config
        .clone()
        .connect(conn.rig.clone())
        .audio_generation(&request.model);
    let call = AudioGenerationRequestBuilder::new(request.text.clone(), voice).build();
    let response = speech
        .call(call)
        .await
        .map_err(|error| conn.rig_failure(&error))?;
    Ok(pcm_of(&response.audio))
}

/// One speech call on a VOICEVOX-compatible engine: an audio query, then
/// the synthesis that answers it as a WAV.
async fn voicevox_speech(
    conn: &Connection,
    request: &TtsRequest,
) -> Result<(Vec<u8>, u32), ProviderError> {
    let speaker = voice_setting(request, "speaker")
        .as_deref()
        .unwrap_or(DEFAULT_SPEAKER)
        .to_owned();
    let query_url = endpoint_url(
        &conn.base,
        "/audio_query",
        &[
            ("speaker", speaker.as_str()),
            ("text", request.text.as_str()),
        ],
    )?;
    let query = read_json(send(conn, conn.http.post(query_url)).await?).await?;
    let synthesis_url = endpoint_url(&conn.base, "/synthesis", &[("speaker", speaker.as_str())])?;
    let response = send(conn, post_json(conn, synthesis_url, &query)?).await?;
    let bytes = read_bytes(response).await?;
    strip_wav(&bytes).ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::Other,
            "the speech engine did not answer a WAV",
        )
    })
}

/// A voice setting of a speech request, as text.
fn voice_setting(request: &TtsRequest, key: &str) -> Option<String> {
    let value = request.voice_settings.get(key)?;
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|number| number.to_string()))
}

/// A URL under the base URL, with query pairs appended.
fn endpoint_url(base: &str, path: &str, pairs: &[(&str, &str)]) -> Result<String> {
    let mut url = url::Url::parse(&format!("{base}{path}"))
        .map_err(|_| anyhow!("the endpoint is not a URL"))?;
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in pairs {
            query.append_pair(key, value);
        }
    }
    Ok(url.into())
}

/// A POST request with a JSON body, on the connection's own client.
fn post_json(conn: &Connection, url: String, body: &Value) -> Result<reqwest::RequestBuilder> {
    Ok(conn
        .http
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(body)?))
}

/// Sends one request, refusing a non-success answer with its status and the
/// wait it asks for: the body is never read into an error, so nothing it
/// echoes leaks.
async fn send(
    conn: &Connection,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, ProviderError> {
    let response = request.send().await.map_err(|error| {
        failure(
            ProviderErrorKind::Unreachable,
            conn.sanitize(error).to_string(),
            None,
        )
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(failure(
        status_kind(status.as_u16()),
        format!("the provider answered HTTP {status}"),
        retry_after(response.headers()),
    ))
}

/// GETs one URL and reads a JSON answer.
async fn get_json(conn: &Connection, url: String) -> Result<Value, ProviderError> {
    read_json(send(conn, conn.http.get(url)).await?).await
}

/// Reads one answer's body whole, bounded, as JSON.
async fn read_json(response: reqwest::Response) -> Result<Value, ProviderError> {
    let bytes = read_bytes(response).await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        failure(
            ProviderErrorKind::Other,
            "the provider's answer is not JSON".to_owned(),
            None,
        )
    })
}

/// Reads one answer's body whole, bounded.
async fn read_bytes(response: reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    let bytes = response.bytes().await.map_err(|_| {
        failure(
            ProviderErrorKind::Unreachable,
            "the answer's body could not be read".to_owned(),
            None,
        )
    })?;
    if bytes.len() > MAX_BODY {
        return Err(failure(
            ProviderErrorKind::Other,
            "the answer's body is too large".to_owned(),
            None,
        ));
    }
    Ok(bytes.to_vec())
}

/// Frames 16-bit mono PCM as a WAV the speech engines accept.
fn encode_wav(rate: u32, pcm: &[u8]) -> Vec<u8> {
    let mut wav = Vec::with_capacity(WAV_HEADER + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((pcm.len() + WAV_HEADER - 8) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

/// The samples of a WAV answer and the rate its `fmt ` chunk names, or
/// `None` when the answer is not a WAV.
fn strip_wav(bytes: &[u8]) -> Option<(Vec<u8>, u32)> {
    if bytes.len() < WAV_HEADER || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let rate = u32::from_le_bytes(bytes[24..28].try_into().ok()?);
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        if &bytes[offset..offset + 4] == b"data" {
            let start = offset + 8;
            let end = (start + size).min(bytes.len());
            return Some((bytes[start..end].to_vec(), rate));
        }
        offset += 8 + size + (size & 1);
    }
    None
}

/// The samples an answer carries: a WAV's own, or raw PCM at the wire rate.
fn pcm_of(bytes: &[u8]) -> (Vec<u8>, u32) {
    strip_wav(bytes).unwrap_or_else(|| (bytes.to_vec(), RAW_PCM_RATE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_plugin_abi::model::{Message, ToolCall, ToolChoice, default_model_priority};
    use rig_core::completion::message::{CallId, Origin, ToolFunction};
    use serde_json::json;

    /// A minimal language request of `text` to the fixture model.
    fn language_request(text: &str) -> LanguageRequest {
        LanguageRequest {
            model: "fixture".to_owned(),
            messages: vec![Message::user(text)],
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            output_schema: None,
            reasoning: None,
            max_tokens: None,
            temperature: None,
            priority: default_model_priority(),
            local_only: false,
            cache_prefix_end: None,
            companion_id: None,
        }
    }

    /// The completion request carries the output schema when one is set,
    /// and none when it is not.
    #[test]
    fn completion_request_forwards_the_output_schema() -> Result<()> {
        let schema = json!({
            "type": "object",
            "properties": { "answer": { "type": "string" } },
            "required": ["answer"],
        });
        let mut with_schema = language_request("hi");
        with_schema.output_schema = Some(schema.clone());
        let completion = completion_request(&with_schema)?;
        assert_eq!(
            completion.output_schema.as_ref().map(Schema::as_value),
            Some(&schema)
        );

        let completion = completion_request(&language_request("hi"))?;
        assert!(completion.output_schema.is_none());
        Ok(())
    }

    /// A value that is not a JSON Schema fails the call with a clear
    /// error instead of reaching a provider.
    #[test]
    fn completion_request_rejects_an_invalid_output_schema() {
        let mut request = language_request("hi");
        request.output_schema = Some(json!("not a schema"));
        let error = completion_request(&request).expect_err("a string is not a schema");
        assert!(error.to_string().contains("output schema"), "{error}");
    }

    /// The turn a provider returns: reasoning whose signature lives in its
    /// provider item, text, and a tool call with its own provider item.
    fn assistant_turn() -> Vec<AssistantContent> {
        vec![
            AssistantContent::reasoning("think first")
                .with_native(json!({"type": "reasoning", "signature": "sig-1"})),
            AssistantContent::text("hello"),
            AssistantContent::ToolCall(ToolCall::new(
                CallId::from_wire("call-1"),
                ToolFunction::new(
                    ToolName::try_from("search").expect("a non-empty tool name"),
                    json!({"q": "rust"}),
                ),
            ))
            .with_native(json!({"id": "call-1", "type": "function"})),
        ]
    }

    /// The collected turn keeps its `origin` and every block's provider
    /// item, and the next request replays it unchanged.
    #[test]
    fn deliver_preserves_origin_and_native_items_for_replay() -> Result<()> {
        let origin = Origin::new("openai.chat", "openai", "fixture");
        let response =
            CompletionResponse::new(assistant_turn(), Usage::new(), origin.clone(), Value::Null)
                .with_finish_reason(FinishReason::ToolCalls);

        let delivered = deliver(&response, &None);
        assert_eq!(delivered.message.origin, Some(origin));
        assert_eq!(delivered.finish_reason, Some(FinishReason::ToolCalls));
        assert_eq!(delivered.raw_finish_reason, None);
        let AssistantContent::Reasoning(reasoning) = &delivered.message.content[0] else {
            anyhow::bail!("the reasoning block is gone");
        };
        assert_eq!(
            reasoning.native.as_ref().map(|native| native.item.clone()),
            Some(json!({"type": "reasoning", "signature": "sig-1"})),
            "the reasoning signature stays in the block's provider item"
        );

        // The next call on the same connection sends the turn back exactly
        // as the provider produced it.
        let mut request = language_request("next");
        request.messages = vec![
            Message::user("hi"),
            Message::Assistant(delivered.message.clone()),
            Message::user("next"),
        ];
        let completion = completion_request(&request)?;
        let Message::Assistant(replayed) = &*completion.chat_history[1] else {
            anyhow::bail!("the assistant turn is gone from the request");
        };
        assert_eq!(
            replayed, &delivered.message,
            "the turn replays with its origin and provider items intact"
        );
        Ok(())
    }

    /// A finish reason outside Rig's vocabulary keeps the provider's own
    /// spelling, and a call the caller aborted reports no finish reason.
    #[test]
    fn deliver_reports_the_finish_reason_cleanly() -> Result<()> {
        let origin = Origin::new("openai.chat", "openai", "fixture");
        let other = CompletionResponse::new(Vec::new(), Usage::new(), origin, Value::Null)
            .with_finish_reason(FinishReason::Other("end_turn".to_owned()));
        let delivered = deliver(&other, &None);
        assert_eq!(
            delivered.finish_reason,
            Some(FinishReason::Other("end_turn".to_owned()))
        );
        assert_eq!(delivered.raw_finish_reason, Some("end_turn".to_owned()));

        let aborted: CompletionResponse = serde_json::from_value(json!({
            "choice": [],
            "usage": {},
            "origin": { "api": "openai.chat", "provider": "openai", "model": "fixture" },
            "aborted": "the caller stopped reading",
            "raw": null,
        }))?;
        let delivered = deliver(&aborted, &None);
        assert_eq!(delivered.finish_reason, None);
        assert_eq!(delivered.raw_finish_reason, None);
        Ok(())
    }
}
