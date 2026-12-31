//! The connection one call travels on, and the four modality calls.
//!
//! Every error a call returns passes through [`Connection::sanitize`], so an
//! API key never reaches a message.

use crate::adapters::{self, AdapterSpec, Family};
use anyhow::{Result, anyhow, ensure};
use ene_domain::types::Modality;
use ene_plugin_abi::host::{LanguageDeltaSink, ProviderProbeResult};
use ene_plugin_abi::model::{
    AssistantMessage, EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    Message, ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo,
    StreamEvent, SttRequest, SttResponse, TokenUsage, ToolDefinition, ToolName, TtsRequest,
    TtsResponse, Usage,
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

const NO_KEY: &str = "";
const DEFAULT_VOICE: &str = "alloy";
const GEMINI_VOICE: &str = "Kore";
const DEFAULT_SPEAKER: &str = "3";
/// The rate raw PCM answers are read at when they carry no WAV header.
const RAW_PCM_RATE: u32 = 24_000;
/// The most one answer's body may carry, in bytes.
const MAX_BODY: usize = 32 * 1024 * 1024;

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
        headers.extend(adapters::auth_header(spec, key.as_deref())?);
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
        let message = error.to_string();
        match self.key.as_deref() {
            Some(key) if !key.is_empty() && message.contains(key) => {
                anyhow!(message.replace(key, "[redacted]"))
            }
            _ => anyhow!(message),
        }
    }

    fn require(&self, modality: Modality, name: &str) -> Result<(), ProviderError> {
        if self.spec.modalities.contains(&modality) {
            return Ok(());
        }
        Err(ProviderError::new(
            ProviderErrorKind::UnsupportedInput,
            format!("the '{}' adapter does not serve {name}", self.spec.id),
        ))
    }

    fn rig_config(&self) -> Result<&ProviderConfig> {
        self.config
            .as_ref()
            .ok_or_else(|| anyhow!("the '{}' adapter speaks no completion API", self.spec.id))
    }

    /// One Rig failure as a typed refusal. Rig's own overflow verdict wins,
    /// and its message is never reused, because the provider's body travels
    /// in it.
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
                None => match error {
                    rig_core::error::ProviderError::Http(_)
                    | rig_core::error::ProviderError::Stalled(_)
                    | rig_core::error::ProviderError::Truncated => ProviderErrorKind::Unreachable,
                    _ => ProviderErrorKind::Other,
                },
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
/// Every status, body and transport error a call returns is built here.
fn failure(
    kind: ProviderErrorKind,
    message: impl Into<String>,
    retry_after: Option<Duration>,
) -> ProviderError {
    ProviderError {
        kind,
        message: message.into(),
        retry_after_ms: match kind {
            ProviderErrorKind::RateLimited => retry_after.map(|wait| wait.as_millis() as u64),
            _ => None,
        },
    }
}

/// The kind one HTTP status names.
fn status_kind(status: u16) -> ProviderErrorKind {
    match status {
        413 => ProviderErrorKind::ContextOverflow,
        401 | 403 => ProviderErrorKind::Auth,
        429 | 503 | 529 => ProviderErrorKind::RateLimited,
        408 | 504 => ProviderErrorKind::Unreachable,
        _ => ProviderErrorKind::Other,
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
        Family::Anthropic => Some(ProviderConfig::Anthropic(
            AnthropicConfig::new(key.unwrap_or(NO_KEY)).with_base_url(base),
        )),
        Family::Gemini => Some(ProviderConfig::Gemini(
            GeminiConfig::new(key.unwrap_or(NO_KEY)).with_base_url(base),
        )),
        Family::Voicevox | Family::RawStt => None,
        _ => {
            let mut config = match spec.family {
                Family::OpenRouter => OpenAIConfig::with_key(&OPENROUTER, key.unwrap_or(NO_KEY)),
                Family::Sakura => OpenAIConfig::with_key(&sakura_dialect(), key.unwrap_or(NO_KEY))
                    .with_route(Route::Chat),
                _ => OpenAIConfig::new(key.unwrap_or(NO_KEY)),
            };
            config = config.with_base_url(base);
            if matches!(spec.family, Family::OpenAi | Family::Compatible) {
                config = config.with_route(match adapters::api_mode(spec, connection) {
                    "responses" => Route::Responses,
                    _ => Route::Chat,
                });
            }
            if key.is_none() {
                // A keyless compatible server gets no header at all, not a placeholder.
                config.auth = Auth::OptionalBearer;
            }
            Some(ProviderConfig::OpenAi(config))
        }
    }
}

/// Sakura's quirks: Chat Completions only, and an embedding reply that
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

/// One language call, streaming deltas to `sink` as they arrive. The host
/// resolves every blob reference to raw image bytes before calling.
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
        if let Item::Event(StreamEvent::Text { text, .. }) = item
            && let Some(sink) = &sink
        {
            sink.on_text(&text);
        }
    }
    let response = stream
        .finish()
        .await
        .map_err(|error| conn.rig_failure(&error))?;
    Ok(collected(&response))
}

/// The collected answer of a finished call.
/// The turn keeps its `origin` and every block's provider item, so the next
/// call on the same provider and model replays a reasoning signature
/// verbatim.
fn collected(response: &CompletionResponse) -> LanguageResponse {
    let message = AssistantMessage::new(response.choice.clone())
        .with_origin(Some(response.origin.clone()))
        .with_stop(Some(response.stop()));
    let usage = token_usage(&response.usage);
    // A call the caller aborted or the provider failed reports no finish
    // reason: how it ended lives in the turn's `stop`.
    let finish_reason = if response.aborted.is_some() || response.error.is_some() {
        None
    } else {
        response.finish_reason()
    };
    LanguageResponse {
        message,
        usage,
        finish_reason,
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

/// The completion request a language request maps to. The messages are
/// Rig's own, so a past assistant turn goes back exactly as the provider
/// produced it.
fn completion_request(request: &LanguageRequest) -> Result<CompletionRequest> {
    let (last, rest) = request
        .messages
        .split_last()
        .ok_or_else(|| anyhow!("a language request needs at least one message"))?;
    let mut completion = CompletionRequest::new(last.clone()).messages(rest.iter().cloned());
    for tool in &request.tools {
        completion = completion.tool(ToolDefinition::new(
            ToolName::new(tool.name.clone())?,
            tool.description.clone(),
            tool.input_schema.clone(),
        ));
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
    // A value that is not a JSON Schema fails the call with a clear error
    // rather than reaching a provider.
    completion.output_schema = request
        .output_schema
        .clone()
        .map(Schema::try_from)
        .transpose()
        .map_err(|error| anyhow!("the output schema is not a valid JSON Schema: {error}"))?;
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
            listed_models(conn, "/models", "data", |entry| {
                let id = entry.get("id")?.as_str()?;
                let declared_images = entry
                    .pointer("/architecture/input_modalities")
                    .and_then(Value::as_array)
                    .map(|modalities| modalities.iter().any(|item| item.as_str() == Some("image")));
                Some((id.to_owned(), id.to_owned(), declared_images))
            })
            .await
        }
        Family::Anthropic => {
            listed_models(conn, "/v1/models", "data", |entry| {
                let id = entry.get("id")?.as_str()?;
                let label = entry
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                Some((id.to_owned(), label.to_owned(), None))
            })
            .await
        }
        Family::Gemini => {
            listed_models(conn, "/v1beta/models", "models", |entry| {
                let name = entry.get("name")?.as_str()?;
                let id = name.strip_prefix("models/").unwrap_or(name);
                let label = entry
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                Some((id.to_owned(), label.to_owned(), None))
            })
            .await
        }
        Family::Voicevox => {
            // One speech model, proved reachable by its speaker list.
            get_json(conn, format!("{}/speakers", conn.base)).await?;
            Ok(vec![model_info(
                conn.spec,
                "voicevox",
                "VOICEVOX",
                Some(false),
            )])
        }
        Family::RawStt => Err(ProviderError::new(
            ProviderErrorKind::UnsupportedInput,
            "the 'raw_stt' adapter does not list models",
        )),
    }
}

/// The entries of a listing answer at `path` under `key`, as models with
/// the adapter's modalities.
async fn listed_models(
    conn: &Connection,
    path: &str,
    key: &str,
    entry: impl Fn(&Value) -> Option<(String, String, Option<bool>)>,
) -> Result<Vec<ProviderModelInfo>, ProviderError> {
    let json = get_json(conn, format!("{}{path}", conn.base)).await?;
    Ok(json
        .get(key)
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |entries| {
            entries
                .iter()
                .filter_map(entry)
                .map(|(id, label, declared_images)| {
                    model_info(conn.spec, &id, &label, declared_images)
                })
                .collect()
        }))
}

/// Checks that one connection answers, and what it offers. A raw endpoint
/// lists nothing, so any answer but a server error proves it is there.
pub(crate) async fn probe(conn: &Connection) -> ProviderProbeResult {
    let models = async {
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
            Ok(Vec::new())
        } else {
            Ok(list_models(conn).await?)
        }
    }
    .await;
    match models {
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

/// One speech-to-text call over 16 kHz mono PCM. `require` has already
/// refused every adapter that does not serve it, and the ones that do all
/// transcribe the same way.
pub(crate) async fn stt(
    conn: &Connection,
    request: SttRequest,
) -> Result<SttResponse, ProviderError> {
    conn.require(Modality::Stt, "speech to text")?;
    transcribe(conn, &request).await
}

/// Posts one recording as a WAV multipart form and reads the transcript.
async fn transcribe(conn: &Connection, request: &SttRequest) -> Result<SttResponse, ProviderError> {
    let wav = encode_wav(request.sample_rate, &request.pcm_s16le)?;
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
        duration_seconds: if request.sample_rate == 0 {
            0.0
        } else {
            (request.pcm_s16le.len() / 2) as f64 / f64::from(request.sample_rate)
        },
    })
}

/// One text-to-speech call, answering mono PCM.
pub(crate) async fn tts(
    conn: &Connection,
    request: TtsRequest,
) -> Result<TtsResponse, ProviderError> {
    conn.require(Modality::Tts, "speech synthesis")?;
    // `require` has already refused every other family, so what remains is
    // Gemini, VOICEVOX and the OpenAI-shaped servers.
    let (pcm, sample_rate) = match conn.spec.family {
        Family::Gemini => gemini_speech(conn, &request).await?,
        Family::Voicevox => voicevox_speech(conn, &request).await?,
        _ => openai_speech(conn, &request).await?,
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
    let url = format!("{}/audio/speech", conn.base);
    let bytes = audio_body(conn, post_json(conn, url, &body)?).await?;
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
    let voice = voice_setting(request, "voice");
    let voice = voice.as_deref().unwrap_or(GEMINI_VOICE).to_owned();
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
    let speaker = voice_setting(request, "speaker");
    let speaker = speaker.as_deref().unwrap_or(DEFAULT_SPEAKER).to_owned();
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
    let bytes = audio_body(conn, post_json(conn, synthesis_url, &query)?).await?;
    strip_wav(&bytes).ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::Other,
            "the speech engine did not answer a WAV",
        )
    })
}

async fn audio_body(
    conn: &Connection,
    request: reqwest::RequestBuilder,
) -> Result<Vec<u8>, ProviderError> {
    read_bytes(send(conn, request).await?).await
}

fn voice_setting(request: &TtsRequest, key: &str) -> Option<String> {
    let value = request.voice_settings.get(key)?;
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|number| number.to_string()))
}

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
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok())
            .map(Duration::from_secs),
    ))
}

async fn get_json(conn: &Connection, url: String) -> Result<Value, ProviderError> {
    read_json(send(conn, conn.http.get(url)).await?).await
}

/// Reads one answer's body whole, bounded, as JSON.
async fn read_json(response: reqwest::Response) -> Result<Value, ProviderError> {
    let bytes = read_bytes(response).await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        failure(
            ProviderErrorKind::Other,
            "the provider's answer is not JSON",
            None,
        )
    })
}

/// Reads one answer's body whole, bounded.
async fn read_bytes(response: reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    let bytes = response.bytes().await.map_err(|_| {
        failure(
            ProviderErrorKind::Unreachable,
            "the answer's body could not be read",
            None,
        )
    })?;
    if bytes.len() > MAX_BODY {
        return Err(failure(
            ProviderErrorKind::Other,
            "the answer's body is too large",
            None,
        ));
    }
    Ok(bytes.to_vec())
}

/// Frames 16-bit mono PCM as a WAV the speech engines accept.
fn encode_wav(rate: u32, pcm: &[u8]) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    // The writer targets memory, so a failure here means the framing itself
    // broke, not the transport.
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)
            .map_err(|error| anyhow!("the WAV header could not be written: {error}"))?;
        for chunk in pcm.as_chunks::<2>().0 {
            writer
                .write_sample(i16::from_le_bytes(*chunk))
                .map_err(|error| anyhow!("the WAV samples could not be written: {error}"))?;
        }
        writer
            .finalize()
            .map_err(|error| anyhow!("the WAV could not be finalized: {error}"))?;
    }
    Ok(cursor.into_inner())
}

/// The samples of a WAV answer and the rate its `fmt ` chunk names, or
/// `None` when the answer is not a 16-bit integer WAV.
fn strip_wav(bytes: &[u8]) -> Option<(Vec<u8>, u32)> {
    let mut reader = hound::WavReader::new(std::io::Cursor::new(bytes)).ok()?;
    let spec = reader.spec();
    if spec.sample_format != hound::SampleFormat::Int || spec.bits_per_sample != 16 {
        return None;
    }
    let mut pcm = Vec::new();
    for sample in reader.samples::<i16>() {
        pcm.extend_from_slice(&sample.ok()?.to_le_bytes());
    }
    Some((pcm, spec.sample_rate))
}

/// The samples an answer carries: a WAV's own, or raw PCM at the wire rate.
fn pcm_of(bytes: &[u8]) -> (Vec<u8>, u32) {
    strip_wav(bytes).unwrap_or_else(|| (bytes.to_vec(), RAW_PCM_RATE))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    #[test]
    fn a_wav_round_trip_preserves_the_samples_at_any_rate() {
        let pcm = pcm_bytes(&[0, 1, -1, 32_767, -32_768, 12_345]);
        for rate in [8_000, 16_000, 24_000, 44_100, 48_000] {
            let wav = encode_wav(rate, &pcm).expect("the WAV is written to memory");
            let (stripped, stripped_rate) = strip_wav(&wav).expect("the WAV reads back");
            assert_eq!(stripped_rate, rate, "rate {rate}");
            assert_eq!(stripped, pcm, "rate {rate}");
        }
    }

    #[test]
    fn an_empty_recording_still_round_trips() {
        let wav = encode_wav(16_000, &[]).expect("the WAV is written to memory");
        let (stripped, rate) = strip_wav(&wav).expect("the WAV reads back");
        assert_eq!(rate, 16_000);
        assert_eq!(stripped, [] as [u8; 0]);
    }

    #[test]
    fn a_wav_that_is_not_16_bit_integer_pcm_is_refused() {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 24_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("the header");
            writer.write_sample(0.5f32).expect("the sample");
            writer.finalize().expect("the finalize");
        }
        assert!(strip_wav(&cursor.into_inner()).is_none());
    }

    #[test]
    fn non_wav_bytes_fall_back_to_raw_pcm_at_the_wire_rate() {
        let bytes = b"not a wav at all";
        assert!(strip_wav(bytes).is_none());
        let (pcm, rate) = pcm_of(bytes);
        assert_eq!(pcm, bytes);
        assert_eq!(rate, RAW_PCM_RATE);
    }
}
