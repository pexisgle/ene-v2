//! The connection one call travels on, and the model listing and probe calls.
//!
//! Every error a call returns passes through [`Connection::sanitize`], so an
//! API key never reaches a message. The modality calls live in [`language`]
//! and [`audio`], the raw HTTP plumbing in [`http`].

mod audio;
mod http;
mod language;

pub(crate) use self::audio::{stt, tts};
pub(crate) use self::language::{embedding, language};

use crate::adapters::{self, AdapterSpec, Family};
use anyhow::{Result, anyhow, ensure};
use ene_domain::types::Modality;
use ene_plugin_abi::host::ProviderProbeResult;
use ene_plugin_abi::model::{
    ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo,
};
use rig_core::http_client::DynHttpClient;
use rig_core::providers::anthropic::AnthropicConfig;
use rig_core::providers::gemini::GeminiConfig;
use rig_core::providers::openai::wire::{Auth, Dialect, DimensionsField, OPENROUTER, Quirks};
use rig_core::providers::openai::{OpenAIConfig, Route};
use rig_core::providers::registry::ProviderConfig;
use serde_json::Value;
use std::time::{Duration, SystemTime};

use self::http::get_json;
use ::http::HeaderMap;

const NO_KEY: &str = "";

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
        let mut headers = HeaderMap::new();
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
