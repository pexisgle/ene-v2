pub(crate) mod agent_platform;
pub(crate) mod catalog;
mod endpoints;
#[cfg(test)]
mod plugin_tests;
pub(crate) mod presets;
mod response;
pub(crate) use endpoints::{check_endpoint, is_sakura, native_provider, receiver};

pub(crate) use response::{ToolOutput, TurnUsage, provider_error, truncate};

use crate::{
    error::{ApiError, invalid},
    plugins::provider::PluginProvider,
    store,
};
use anyhow::{Context, Result, ensure};
use connectrpc::ErrorCode;
use ene_core::mind::{Prompt, Role};
use ene_rpc::{Connection, ModelSelection, ProviderKind};
use futures_util::StreamExt as _;
use rig_core::{
    catalog::Catalog,
    completion::{CompletionRequest, CompletionResponse, Message, ToolDefinition},
    error::ProviderError,
    http_client::DynHttpClient,
    message::{
        DocumentSourceKind, Image, ImageMediaType, StopReason, ToolCall, ToolResultContent,
        UserContent,
    },
    providers::{
        openai::{OpenAI, OpenAIConfig},
        registry::{ProviderConfig, ProviderId},
    },
};
use std::{future::Future, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub(crate) async fn bounded_body(
    response: reqwest::Response,
    limit: usize,
) -> Result<bytes::Bytes> {
    use http_body_util::{BodyExt as _, LengthLimitError, Limited};
    let body = Limited::new(reqwest::Body::from(response), limit)
        .collect()
        .await
        .map_err(|e| {
            if e.is::<LengthLimitError>() {
                anyhow::anyhow!("response body exceeds limit")
            } else {
                anyhow::anyhow!("response body could not be read")
            }
        })?;
    Ok(body.to_bytes())
}

pub(super) async fn read_stream(
    response: rig_core::http_client::StreamingResponse,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut stream = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| anyhow::anyhow!("response body could not be read"))?;
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "response body exceeds limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Clone)]
pub(crate) struct Models {
    pub(crate) http: reqwest::Client,
    pub(crate) catalog: catalog::ModelCatalog,
    voicevox: crate::voice::voicevox::Engine,
    db: sqlx::SqlitePool,
    state: std::path::PathBuf,
    pub mcp: crate::mcp::Pool,
}

#[derive(Clone)]
pub(crate) struct Model {
    pub selection: ModelSelection,
    pub connection: Connection,
    adapter: Adapter,
    pub(crate) metadata: catalog::ModelMetadata,
    input_limit: Option<u32>,
    pub(crate) http: DynHttpClient,
    pub(crate) endpoint: String,
    list_override: Option<Box<PluginProvider>>,
    pub(crate) embedding_space: Option<String>,
    pub(crate) raw_transcription: bool,
}

#[derive(Clone)]
enum Adapter {
    Compatible(Box<OpenAI>),
    Native(Box<Native>),
    Plugin {
        client: Box<OpenAI>,
        provider: Box<PluginProvider>,
    },
    Voicevox {
        engine: crate::voice::voicevox::Engine,
        secret: Option<String>,
    },
    Google(agent_platform::AgentPlatform),
}

#[derive(Clone)]
struct Native {
    provider: ProviderId,
    config: ProviderConfig,
}

fn compatible_config(endpoint: &str, secret: String, sakura: bool) -> OpenAIConfig {
    if sakura {
        use rig_core::providers::openai::wire::{Dialect, DimensionsField, Quirks, Route};
        let mut quirks = Quirks::openai();
        quirks.completion_route = Route::Chat;
        quirks.embedding.requires_usage = false;
        quirks.embedding.dimensions = DimensionsField::Ignored;
        let dialect = Dialect::gateway(
            "sakura",
            "https://api.ai.sakura.ad.jp/v1",
            "SAKURA_AI_API_KEY",
        )
        .with_quirks(quirks);
        OpenAIConfig::with_key(&dialect, secret)
            .with_base_url(endpoint)
            .with_route(Route::Chat)
    } else {
        OpenAIConfig::new(secret).with_base_url(endpoint)
    }
}

fn package_endpoint(
    route: &ene_plugin::ProviderRoute,
    endpoint: &str,
    connection: &Connection,
) -> Result<url::Url> {
    if matches!(route, ene_plugin::ProviderRoute::Rig(id) if id == ene_core::agent_platform::ADAPTER)
    {
        if connection.plugin_id != "google-agent-platform" {
            return Err(invalid("Google publisher routing requires its own package"));
        }
        return check_endpoint(&agent_platform::publisher(connection)?);
    }
    check_endpoint(endpoint)
}

fn rig_adapter(
    id: &str,
    secret: &str,
    endpoint: &str,
    connection: &Connection,
    http: DynHttpClient,
) -> Result<Adapter> {
    match id {
        "openai" | "sakura" | "raw" => Ok(Adapter::Compatible(Box::new(
            compatible_config(endpoint, secret.into(), id == "sakura").connect(http),
        ))),
        ene_core::agent_platform::ADAPTER => Ok(Adapter::Google(
            agent_platform::AgentPlatform::new(http, connection, Some(secret))?,
        )),
        id => {
            let provider = native_provider(id)?;
            let config = provider
                .config(secret)
                .ok_or_else(|| invalid("unsupported provider adapter"))?
                .with_base_url(endpoint);
            Ok(Adapter::Native(Box::new(Native { provider, config })))
        }
    }
}

impl Models {
    pub(crate) fn new(db: sqlx::SqlitePool, state: std::path::PathBuf) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            db,
            state,
            catalog: catalog::ModelCatalog::default(),
            mcp: crate::mcp::Pool::default(),
            voicevox: crate::voice::voicevox::Engine::new(http.clone()),
            http,
        })
    }

    pub(crate) async fn credential(&self, connection: &Connection) -> Result<Option<String>> {
        if connection.kind == ProviderKind::Plugin
            && (connection.credential_configured || connection.credential_env.is_some())
            && connection.provider_auth_identity
                != crate::configuration::providers::authority(
                    &mut *self.db.acquire().await?,
                    connection,
                )
                .await?
        {
            return Err(crate::error::denied(
                "provider credential permissions changed",
            ));
        }
        if let Some(name) = &connection.credential_env {
            return std::env::var(name).map(Some).map_err(|_| {
                ApiError(
                    ErrorCode::Unauthenticated,
                    "configured environment credential is missing",
                )
                .into()
            });
        }
        if !connection.credential_configured {
            return Ok(None);
        }
        let row = sqlx::query_as::<_, (String, String)>(
            "SELECT destination,slot FROM credentials WHERE connection_id=?",
        )
        .bind(&connection.id)
        .fetch_optional(&self.db)
        .await?;
        let account = row
            .filter(|(destination, _)| {
                receiver(connection).is_ok_and(|selected| selected == *destination)
            })
            .map(|(_, slot)| slot)
            .ok_or(ApiError(
                ErrorCode::Unauthenticated,
                "credential does not match its provider",
            ))?;
        let state = self.state.clone();
        let secret =
            tokio::task::spawn_blocking(move || crate::keyring::get_secret(&state, &account))
                .await??;
        Ok(Some(secret))
    }

    pub(crate) async fn write_credential(
        &self,
        account: String,
        secret: Option<String>,
    ) -> Result<()> {
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            crate::keyring::set_secret(&state, &account, secret.as_deref())
        })
        .await??;
        Ok(())
    }

    pub(crate) async fn model(
        &self,
        selection: ModelSelection,
        connection: Connection,
    ) -> Result<Model> {
        if !connection.enabled {
            return Err(ApiError(ErrorCode::FailedPrecondition, "provider disabled").into());
        }
        check_endpoint(&connection.endpoint)?;
        let endpoint = connection.endpoint.trim_end_matches('/');
        let mut http = DynHttpClient::new(rig_reqwest::ReqwestClient::from(self.http.clone()));
        let mut metadata = self.catalog.metadata(&connection, &selection.model);
        let mut list_override = None;
        let mut embedding_space = None;
        let mut raw_transcription =
            connection.kind != ProviderKind::Plugin && connection.adapter == "raw";
        let mut effective_endpoint = endpoint.to_owned();
        let adapter = match connection.kind.as_known() {
            Some(ProviderKind::OpenaiCompatible)
                if crate::voice::options::Options::parse(&connection)
                    .is_ok_and(|options| options.is_sakura_voicevox()) =>
            {
                Adapter::Voicevox {
                    engine: self.voicevox.clone(),
                    secret: self.credential(&connection).await?,
                }
            }
            Some(ProviderKind::OpenaiCompatible) => {
                let secret = self.credential(&connection).await?.unwrap_or_default();
                let config = compatible_config(endpoint, secret, is_sakura(&connection));
                Adapter::Compatible(Box::new(config.connect(http.clone())))
            }
            Some(ProviderKind::Plugin) => {
                use ene_plugin::ProviderRoute;
                let resolved = crate::plugins::catalog::resolve(
                    &self.db,
                    &connection,
                    selection.role.as_known(),
                )
                .await?;
                metadata.embedding_dimensions = resolved.embedding_width(&selection.model);
                let route = resolved.route.clone();
                raw_transcription = matches!(&route, ProviderRoute::Rig(id) if id == "raw");
                let wasm_list = resolved.wasm_list;
                embedding_space = resolved.embedding_identity(&connection)?;
                let endpoint = resolved.endpoint.trim_end_matches('/').to_owned();
                effective_endpoint.clone_from(&endpoint);
                let authorized = package_endpoint(&route, &endpoint, &connection)?;
                let plugin = Box::pin(PluginProvider::bind(
                    self.db.clone(),
                    self,
                    connection.clone(),
                    resolved,
                    authorized,
                ))
                .await?;
                if wasm_list {
                    list_override = Some(Box::new(plugin.clone()));
                }
                match route {
                    ProviderRoute::Wasm => {
                        if connection.plugin_id == "voicevox"
                            && plugin.extension == ene_plugin::Extension::Tts
                        {
                            self.voicevox.ensure_local(&connection).await?;
                        }
                        let client = OpenAIConfig::new("plugin")
                            .with_base_url(&endpoint)
                            .connect(plugin.clone());
                        Adapter::Plugin {
                            client: Box::new(client),
                            provider: Box::new(plugin),
                        }
                    }
                    ProviderRoute::Rig(id) => {
                        http = DynHttpClient::new(crate::plugins::provider::PackageHttp::new(
                            plugin,
                            self.http.clone(),
                        ));
                        rig_adapter(&id, "package", &endpoint, &connection, http.clone())?
                    }
                }
            }
            Some(ProviderKind::Native) => {
                let secret = self.credential(&connection).await?.unwrap_or_default();
                rig_adapter(
                    &connection.adapter,
                    &secret,
                    endpoint,
                    &connection,
                    http.clone(),
                )?
            }
            Some(ProviderKind::Voicevox) => Adapter::Voicevox {
                engine: self.voicevox.clone(),
                secret: self.credential(&connection).await?,
            },
            _ => return Err(invalid("connection cannot serve this model role")),
        };
        if let Some(accepts_images) = selection
            .image_input
            .filter(|value| !*value || self.catalog.spec(&connection, &selection.model).is_none())
        {
            metadata.image_input = accepts_images;
        }
        let input_limit = self.catalog.context(&connection, &selection.model);
        Ok(Model {
            selection,
            connection,
            metadata,
            input_limit,
            adapter,
            http,
            endpoint: effective_endpoint,
            list_override,
            embedding_space,
            raw_transcription,
        })
    }

    pub(crate) async fn verify_openrouter_key(&self, model: &Model) -> Result<()> {
        use rig_core::http_client::HttpClientExt as _;
        let connection = &model.connection;
        let mut request =
            http::Request::get(format!("{}/key", model.endpoint.trim_end_matches('/')));
        match connection.kind.as_known() {
            Some(ProviderKind::Native) if connection.adapter == "openrouter" => {
                let secret = self.credential(connection).await?.ok_or(ApiError(
                    ErrorCode::Unauthenticated,
                    "OpenRouter API key is missing",
                ))?;
                let mut key = http::HeaderValue::from_str(&format!("Bearer {secret}"))?;
                key.set_sensitive(true);
                request = request.header(http::header::AUTHORIZATION, key);
            }
            Some(ProviderKind::Plugin)
                if connection.plugin_id == "openrouter" && model.plugin().is_none() => {}
            _ => return Ok(()),
        }
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            model.http.send(request.body(bytes::Bytes::new())?),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(ApiError(
            ErrorCode::Unavailable,
            "configured provider unavailable",
        ))?;
        match response.status() {
            status if status.is_success() => Ok(()),
            http::StatusCode::UNAUTHORIZED => {
                Err(ApiError(ErrorCode::Unauthenticated, "provider rejected credentials").into())
            }
            http::StatusCode::FORBIDDEN => {
                Err(ApiError(ErrorCode::PermissionDenied, "provider denied access").into())
            }
            http::StatusCode::TOO_MANY_REQUESTS => {
                Err(ApiError(ErrorCode::ResourceExhausted, "provider rate limit reached").into())
            }
            _ => Err(ApiError(ErrorCode::Unavailable, "configured provider unavailable").into()),
        }
    }
}

impl Model {
    pub(crate) fn openai(&self) -> Result<OpenAI> {
        match &self.adapter {
            Adapter::Compatible(client) | Adapter::Plugin { client, .. } => {
                Ok(client.as_ref().clone())
            }
            Adapter::Native(native) => match &native.config {
                ProviderConfig::OpenAi(config) => Ok(config.clone().connect(self.http.clone())),
                _ => Err(invalid("role requires an OpenAI-compatible provider")),
            },
            _ => Err(invalid("role requires an OpenAI-compatible provider")),
        }
    }

    pub(crate) fn gemini(&self) -> Option<rig_core::providers::gemini::Gemini> {
        let Adapter::Native(native) = &self.adapter else {
            return None;
        };
        if let ProviderConfig::Gemini(config) = &native.config {
            return Some(config.clone().connect(self.http.clone()));
        }
        None
    }

    pub(crate) fn plugin(&self) -> Option<&PluginProvider> {
        match &self.adapter {
            Adapter::Plugin { provider, .. } => Some(provider),
            _ => None,
        }
    }

    pub(crate) fn voicevox(&self) -> Option<(&crate::voice::voicevox::Engine, Option<&str>)> {
        match &self.adapter {
            Adapter::Voicevox { engine, secret } => Some((engine, secret.as_deref())),
            _ => None,
        }
    }

    fn completion(&self) -> Result<rig_core::DynModel<rig_core::operation::Completion>> {
        let model = &self.selection.model;
        match &self.adapter {
            Adapter::Google(google) => google.completion(model),
            Adapter::Native(native) => {
                let http = self.http.clone();
                let facts = Catalog::builtin().facts(native.provider, model);
                Ok(native.config.completion_model(model, http, facts))
            }
            _ => Ok(self.openai()?.chat(model).erase()),
        }
    }

    pub(crate) async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse> {
        let response = self.reply(&request, None).await?;
        ensure!(
            !response.stop().is_failure(),
            "provider returned a failed completion"
        );
        Ok(response)
    }

    pub(crate) async fn text(&self, system: &str, input: &str) -> Result<String> {
        self.vision_text(system, input, None).await
    }

    pub(crate) async fn vision_text(
        &self,
        system: &str,
        input: &str,
        frame: Option<&ene_rpc::ScreenFrame>,
    ) -> Result<String> {
        let mut request = CompletionRequest::new(input);
        if let Some(frame) = frame.filter(|_| self.metadata.image_input) {
            use base64::Engine as _;
            let image = Image {
                data: DocumentSourceKind::Base64(
                    base64::engine::general_purpose::STANDARD.encode(&frame.jpeg),
                ),
                media_type: Some(ImageMediaType::JPEG),
                ..Default::default()
            };
            if let Some(Message::User { content }) =
                request.chat_history.last_mut().map(Arc::make_mut)
            {
                content.push(UserContent::Image(image));
            }
        }
        request
            .chat_history
            .insert(0, Arc::new(Message::system(system)));
        request.max_tokens = Some(self.output_limit().unwrap_or(4096).min(4096));
        let output = self.complete(request).await?.text();
        ensure!(!output.trim().is_empty(), "provider returned no text");
        Ok(output)
    }

    pub(crate) async fn models(&self) -> Result<Vec<String>> {
        if let Some(plugin) = self.list_override.as_deref().or_else(|| self.plugin()) {
            if plugin.extension == ene_plugin::Extension::Tts {
                return plugin.voices().await;
            }
            return plugin.models().await;
        }
        if let Some((engine, secret)) = self.voicevox() {
            return engine.speakers(&self.connection, secret).await;
        }
        if let Adapter::Google(google) = &self.adapter {
            return google.models().await;
        }
        let list = if let Adapter::Native(native) = &self.adapter {
            let http = self.http.clone();
            match native.config.clone() {
                ProviderConfig::OpenAi(config) => config.connect(http).list_models().await,
                ProviderConfig::Anthropic(config) => config.connect(http).list_models().await,
                ProviderConfig::Gemini(config) => config.connect(http).list_models().await,
            }
        } else {
            self.openai()?.list_models().await
        }
        .map_err(provider_error)?;
        Ok(list.data.into_iter().map(|model| model.id).collect())
    }

    pub(crate) async fn embed(
        &self,
        inputs: Vec<String>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>> {
        // The operator may pin the width a model should answer with; zero means
        // the provider decides, and recall reads the width from the answer.
        let dimensions = usize::try_from(self.selection.dimensions).unwrap_or(0);
        let pinned = (dimensions > 0).then_some(dimensions);
        let count = inputs.len();
        let vectors: Vec<Vec<f64>> = if let Some(plugin) = self.plugin() {
            let (value, _, _) = plugin
                .invoke(
                    ene_plugin::Operation::Embed {
                        request: ene_plugin::EmbeddingRequest {
                            endpoint: plugin.endpoint().to_owned(),
                            options: plugin.options.clone(),
                            model: self.selection.model.clone(),
                            inputs,
                            dimensions,
                        },
                    },
                    cancel,
                )
                .await?;
            let result: ene_plugin::EmbeddingResult = serde_json::from_value(value)?;
            result
                .vectors
                .into_iter()
                .map(|vector| vector.into_iter().map(f64::from).collect())
                .collect()
        } else {
            let adapter = if let Some(gemini) = self.gemini() {
                gemini.embedding(&self.selection.model, pinned).erase()
            } else {
                self.openai()?
                    .embedding(&self.selection.model, pinned)
                    .erase()
            };
            let vectors = tokio::select! {
                () = cancel.cancelled() => anyhow::bail!("embedding cancelled"),
                reply = adapter.call(inputs) => reply.map_err(provider_error)?,
            };
            vectors
                .embeddings
                .into_iter()
                .map(|vector| vector.vec)
                .collect()
        };
        response::validate_embeddings(&vectors, count, pinned)?;
        Ok(vectors)
    }

    fn output_limit(&self) -> Option<u64> {
        (self.metadata.max_output_tokens > 0)
            .then_some(u64::from(self.metadata.max_output_tokens.min(4096)))
    }

    pub(crate) fn budget(&self) -> usize {
        let requested = match self.selection.context_bytes {
            0 => u32::MAX,
            bytes => bytes.clamp(1024, 1_048_576),
        };
        let input = self.input_limit.unwrap_or_else(|| requested.min(16_000));
        let available = if self.metadata.context_window > 0 {
            let reserve = self
                .output_limit()
                .unwrap_or(1024)
                .min(u64::from(self.metadata.context_window / 4)) as u32;
            input.min(self.metadata.context_window.saturating_sub(reserve))
        } else {
            input
        };
        available.min(requested) as usize
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use bytes::Bytes;

    #[tokio::test]
    async fn streamed_bodies_may_reach_the_limit_but_never_exceed_it() -> Result<()> {
        let response = || {
            let chunks = ["ab", "cd"]
                .map(|text| Ok::<_, std::io::Error>(Bytes::from_static(text.as_bytes())));
            reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(
                futures_util::stream::iter(chunks),
            )))
        };
        assert_eq!(bounded_body(response(), 4).await?, "abcd");
        assert!(bounded_body(response(), 3).await.is_err());
        Ok(())
    }
}
