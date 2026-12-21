pub(crate) mod catalog;
mod context;
mod endpoints;
pub(crate) mod presets;
mod response;
mod transport;
pub(crate) use endpoints::{check_endpoint, receiver};

pub(crate) use response::{
    Ask, DIALOGUE_TOOL_ROUNDS, TOOL_CALL_AS_TEXT, TOOL_CONTEXT_EXCEEDED, TOOL_ROUND_LIMIT,
    ToolOutput, TurnUsage, WORK_TOOL_ROUNDS, leaks_tool_call_markup, provider_error, truncate,
};

use crate::{
    error::{ApiError, invalid, status_error},
    plugins::PluginProvider,
    store,
};
use anyhow::{Context, Result, ensure};
use connectrpc::ErrorCode;
use ene_core::mind::{Action, Prompt, Role};
use ene_rpc::{
    Connection, ModelSelection, ProviderKind, ReasoningEffort, model_selection::Role as ModelRole,
};
use futures_util::StreamExt as _;
use rig_core::{
    catalog::Catalog,
    completion::{
        AssistantContent, AssistantMessage, CacheRetention, CompletionRequest, CompletionResponse,
        GenerationOptions, Message, OnUnsupported, Reasoning, ToolDefinition,
    },
    error::ProviderError,
    http_client::DynHttpClient,
    message::{
        DocumentSourceKind, Image, ImageMediaType, StopReason, ToolCall, ToolFunction, ToolName,
        ToolResultContent, UserContent,
    },
    providers::{
        openai::{OpenAI, OpenAIConfig},
        registry::{ProviderConfig, ProviderId},
    },
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
    time::Duration,
};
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
    /// The VOICEVOX engine every local style is loaded through.
    pub(crate) voicevox: crate::voice::voicevox::Engine,
    pub(crate) db: sqlx::SqlitePool,
    pub(crate) state: std::path::PathBuf,
    pub mcp: crate::mcp::Pool,
    pub(crate) processes: crate::plugins::Processes,
    pub(crate) local: crate::local::Local,
    /// Credentials already resolved, keyed by the connection and the revision
    /// it resolved at: a turn reads the keychain once, not once per request.
    credentials: Arc<parking_lot::Mutex<HashMap<CredentialKey, Option<String>>>>,
    /// What each connection's own server last reported its models' context
    /// windows to be, so a turn does not ask again.
    windows: context::EndpointWindows,
}

#[derive(Clone)]
pub(crate) struct Model {
    pub selection: ModelSelection,
    pub connection: Connection,
    pub(crate) adapter: Adapter,
    pub(crate) metadata: catalog::ModelMetadata,
    /// How this assignment uses the model, read once from its `params_json`.
    pub(crate) params: ene_rpc::ModelParams,
    input_limit: Option<u32>,
    pub(crate) http: DynHttpClient,
    pub(crate) endpoint: String,
    /// The prompt-cache routing key of the conversation this model serves.
    cache_key: String,
}

/// How a model is spoken to, decided once when it is resolved. Every role
/// (completion, embedding, speech, transcription) dispatches on this one value,
/// so the code that uses a model never asks which provider serves it.
#[derive(Clone)]
pub(crate) enum Adapter {
    /// A server that speaks OpenAI's protocol.
    Compatible(Box<OpenAI>),
    /// A provider Rig knows natively (OpenAI, Anthropic, Gemini, OpenRouter).
    Native(Box<Native>),
    /// A VOICEVOX-compatible speech engine.
    Voicevox,
    /// A plugin's own JSON-RPC process.
    Plugin(Box<PluginProvider>),
    /// An OpenAI-compatible server whose transcription takes a raw WAV body.
    Raw(Box<OpenAI>),
    /// One of the host's own engines, reached over OpenAI's protocol.
    Local(crate::local::catalog::Engine, Box<OpenAI>),
}

#[derive(Clone)]
pub(crate) struct Native {
    provider: ProviderId,
    config: ProviderConfig,
}

/// The connection and the revision a credential was resolved at.
type CredentialKey = (String, i64);

/// Rig needs a key to build a request; the connection's HTTP client replaces
/// it with the real credential.
const PLACEHOLDER_KEY: &str = "placeholder";

/// The name a role gives a prompt-cache key, such as `"dialogue"`.
fn role_name(selection: &ModelSelection) -> String {
    selection
        .role
        .as_known()
        .map_or("unspecified", ModelRole::name)
        .to_owned()
}

/// The rig reasoning setting an effort asks for, or `None` when the selection
/// leaves the model's own default standing.
fn reasoning(effort: Option<ReasoningEffort>) -> Option<Reasoning> {
    use rig_core::completion::Effort as RigEffort;
    Some(match effort? {
        ReasoningEffort::Off => Reasoning::Off,
        ReasoningEffort::Minimal => Reasoning::Effort(RigEffort::Minimal),
        ReasoningEffort::Low => Reasoning::Effort(RigEffort::Low),
        ReasoningEffort::Medium => Reasoning::Effort(RigEffort::Medium),
        ReasoningEffort::High => Reasoning::Effort(RigEffort::High),
        ReasoningEffort::Xhigh => Reasoning::Effort(RigEffort::XHigh),
        ReasoningEffort::Max => Reasoning::Effort(RigEffort::Max),
        _ => return None,
    })
}

fn compatible_config(endpoint: &str, sakura: bool) -> OpenAIConfig {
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
        OpenAIConfig::with_key(&dialect, PLACEHOLDER_KEY)
            .with_base_url(endpoint)
            .with_route(Route::Chat)
    } else {
        OpenAIConfig::new(PLACEHOLDER_KEY).with_base_url(endpoint)
    }
}

/// Whether `endpoint` is OpenAI's own API rather than another server that
/// speaks its protocol.
pub(crate) fn openai_api(endpoint: &str) -> bool {
    url::Url::parse(endpoint).is_ok_and(|url| url.host_str() == Some("api.openai.com"))
}

/// The API an `openai-compatible` connection is reached on. A compatible
/// server says nothing about which APIs it serves, so the connection names it
/// in its options as `"api"`; Chat Completions, the one every such server
/// serves, when it names none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompatibleApi {
    Chat,
    Responses,
}

impl CompatibleApi {
    /// The API `connection` names; Chat Completions for Sakura and Raw, which
    /// fix their own.
    pub(crate) fn of(connection: &Connection) -> Result<Self> {
        let options = connection.options_json.trim();
        if connection.adapter != "openai-compatible" || options.is_empty() {
            return Ok(Self::Chat);
        }
        let options: serde_json::Value = serde_json::from_str(options)
            .map_err(|_| crate::error::reject(ene_rpc::ErrorReason::OptionsNotObject))?;
        match options.get("api") {
            None => Ok(Self::Chat),
            Some(serde_json::Value::String(api)) if api == "chat" => Ok(Self::Chat),
            Some(serde_json::Value::String(api)) if api == "responses" => Ok(Self::Responses),
            Some(_) => Err(invalid(
                r#"provider option "api" must be "chat" or "responses""#,
            )),
        }
    }
}

/// The Rig catalog id of a native adapter. OpenAI's own API is one, so Rig
/// picks each model's API from its catalog (GPT-6 calls tools only through
/// Responses); a server that only speaks its protocol is `openai-compatible`.
fn rig_id(adapter: &str) -> Option<&'static str> {
    match adapter {
        "openai" => Some("openai"),
        "anthropic" => Some("anthropic"),
        "gemini" => Some("gcp.gemini"),
        "openrouter" => Some("openrouter"),
        _ => None,
    }
}

impl Models {
    pub(crate) fn new(db: sqlx::SqlitePool, state: std::path::PathBuf) -> Result<Self> {
        let http = crate::net::client_builder()
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            db,
            catalog: catalog::ModelCatalog::default(),
            mcp: crate::mcp::Pool::default(),
            voicevox: crate::voice::voicevox::Engine::new(http.clone()),
            processes: crate::plugins::Processes::default(),
            local: crate::local::Local::new(&state)?,
            credentials: Arc::default(),
            windows: context::EndpointWindows::default(),
            state,
            http,
        })
    }

    /// The credential this connection authenticates with, resolved once and
    /// kept until the connection or its revision changes.
    pub(crate) async fn credential(&self, connection: &Connection) -> Result<Option<String>> {
        let key = (connection.id.clone(), connection.revision);
        if let Some(cached) = self.credentials.lock().get(&key) {
            return Ok(cached.clone());
        }
        let secret = self.resolve_credential(connection).await?;
        self.credentials.lock().insert(key, secret.clone());
        Ok(secret)
    }

    /// Forgets the cached credential of a connection, so the next request reads
    /// the keychain again.
    pub(crate) fn forget_credential(&self, connection: &str) {
        self.credentials
            .lock()
            .retain(|(id, _), _| id.as_str() != connection);
    }

    async fn resolve_credential(&self, connection: &Connection) -> Result<Option<String>> {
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
        if connection.kind != ProviderKind::Model {
            return Err(invalid("connection cannot serve this model role"));
        }
        if !connection.enabled {
            return Err(ApiError(ErrorCode::FailedPrecondition, "provider disabled").into());
        }
        if connection.adapter == crate::local::ADAPTER {
            return self.local_model(selection, connection).await;
        }
        let plugin = connection.adapter == "plugin";
        let synthesis = selection.role.as_known() == Some(ModelRole::Synthesis);
        let mut endpoint = if plugin && connection.endpoint.is_empty() {
            url::Url::parse("http://localhost/")?
        } else {
            check_endpoint(&connection.endpoint)?
        };
        // Sakura serves a VOICEVOX-compatible speech API under /tts/v1.
        if connection.adapter == "sakura" && synthesis {
            endpoint.set_path("/tts/v1");
        }
        let credential = self.credential(&connection).await?;
        let http = DynHttpClient::new(transport::ConnectionHttp::new(
            &connection,
            &endpoint,
            credential.as_deref(),
            self.http.clone(),
        )?);
        let base = endpoint.as_str().trim_end_matches('/').to_owned();
        let adapter = match connection.adapter.as_str() {
            "plugin" => Adapter::Plugin(Box::new(PluginProvider::bind(self, &connection).await?)),
            "voicevox" => Adapter::Voicevox,
            "sakura" if synthesis => Adapter::Voicevox,
            "openai-compatible" | "sakura" => Adapter::Compatible(Box::new(
                compatible_config(&base, connection.adapter == "sakura").connect(http.clone()),
            )),
            "raw" => Adapter::Raw(Box::new(
                compatible_config(&base, false).connect(http.clone()),
            )),
            other => {
                let provider = rig_id(other)
                    .and_then(ProviderId::catalog)
                    .ok_or_else(|| invalid("unknown provider adapter"))?;
                let config = provider
                    .config(PLACEHOLDER_KEY)
                    .ok_or_else(|| invalid("unknown provider adapter"))?
                    .with_base_url(&base);
                Adapter::Native(Box::new(Native { provider, config }))
            }
        };
        let params = ene_rpc::ModelParams::of(&selection);
        let known = self.catalog.index();
        let mut metadata =
            self.catalog
                .metadata(&connection, &selection.model, params.image_input, &known);
        metadata.embedding_dimensions =
            presets::embedding_width(&connection.adapter, &connection.endpoint, &selection.model);
        // Only a language model reads a context, so no other role is worth a
        // request to its server.
        let language = selection
            .role
            .as_known()
            .and_then(ModelRole::kind)
            .is_some_and(|kind| kind == ene_rpc::ModelKind::Language);
        let window = self
            .window(
                &connection,
                &selection.model,
                &params,
                language.then(|| context::Sizing::new(&connection, &base, &http, &self.windows)),
                &known,
            )
            .await;
        metadata.context_window = window.tokens;
        metadata.context_source = window.source;
        tracing::debug!(
            model = %selection.model,
            window = window.tokens,
            source = window.source.name(),
            "model context window"
        );
        // A catalog row may cap input below the window the model was sized
        // with; the smaller of the two is what a request may carry.
        let input_limit = self
            .catalog
            .context(&connection, &selection.model)
            .map_or(window.tokens, |limit| limit.min(window.tokens));
        Ok(Model {
            cache_key: role_name(&selection),
            params,
            selection,
            connection,
            metadata,
            input_limit: Some(input_limit),
            adapter,
            http,
            endpoint: base,
        })
    }

    /// A model on the host's local runtime: its server is started on first use
    /// and reached on loopback with the key the host gave it.
    async fn local_model(
        &self,
        selection: ModelSelection,
        connection: Connection,
    ) -> Result<Model> {
        let mut metadata = catalog::ModelMetadata::default();
        let spec = crate::local::catalog::spec(&selection.model)
            .ok_or_else(|| invalid("unknown local model"))?;
        let running = self
            .local
            .ensure(&selection.model, &CancellationToken::new())
            .await?;
        use crate::local::catalog::Engine;
        let base = match spec.engine {
            Engine::Whisper | Engine::Voicevox => running.url.clone(),
            Engine::Llama | Engine::Speech => format!("{}/v1", running.url),
        };
        let endpoint = url::Url::parse(&base)?;
        // Every request this model makes holds the server it reaches, and the
        // server's idle time runs between them: the model outliving a request
        // keeps nothing running.
        let http = DynHttpClient::new(
            transport::ConnectionHttp::new(
                &connection,
                &endpoint,
                running.key.as_deref(),
                self.http.clone(),
            )?
            .serving(Some(running)),
        );
        // A model the host runs itself reads pictures when its engine holds
        // them: the person may turn that off, but no setting gives an engine
        // what it does not have.
        let params = ene_rpc::ModelParams::of(&selection);
        metadata.image_input =
            spec.serves(crate::local::catalog::Use::Vision) && params.image_input != Some(false);
        metadata.embedding_dimensions = spec.dimensions;
        // The host starts the engine with the context its catalog gives the
        // model; a number the person typed overrules what the prompt may use.
        let window = context::defined(params.context_window, spec.context);
        metadata.context_window = window.tokens;
        metadata.context_source = window.source;
        tracing::debug!(
            model = %selection.model,
            window = window.tokens,
            source = window.source.name(),
            "model context window"
        );
        Ok(Model {
            cache_key: role_name(&selection),
            params,
            selection,
            connection,
            adapter: if spec.engine == Engine::Voicevox {
                Adapter::Voicevox
            } else {
                Adapter::Local(
                    spec.engine,
                    Box::new(compatible_config(&base, false).connect(http.clone())),
                )
            },
            metadata,
            input_limit: None,
            http,
            endpoint: base,
        })
    }

    /// The models `connection` offers for `role`, each with the settings it
    /// takes. The host's own runtime lists its catalog, downloaded or not,
    /// without starting any of it.
    pub(crate) async fn list(
        &self,
        role: Option<ModelRole>,
        connection: Connection,
    ) -> Result<Vec<ene_rpc::ModelInfo>> {
        let role = role.filter(|role| *role != ModelRole::Unspecified);
        if connection.adapter == crate::local::ADAPTER {
            return Ok(match role {
                Some(role) => self.local.models(role).await,
                None => Vec::new(),
            });
        }
        let selection = ModelSelection {
            role: role.unwrap_or(ModelRole::Unspecified).into(),
            connection_id: connection.id.clone(),
            ..Default::default()
        };
        let model = self.model(selection, connection.clone()).await?;
        self.verify_openrouter_key(&model).await?;
        let ids = model.models().await?;
        // A language model is listed with the context window the host would
        // use for it, which the settings show beside the number a person may
        // type; no other role reads a context.
        let language = role
            .and_then(ModelRole::kind)
            .is_some_and(|kind| kind == ene_rpc::ModelKind::Language);
        let sizing = language.then(|| {
            context::Sizing::new(
                &model.connection,
                &model.endpoint,
                &model.http,
                &self.windows,
            )
        });
        let params = ene_rpc::ModelParams::default();
        let known = self.catalog.index();
        let mut listed = Vec::with_capacity(ids.len());
        for id in ids {
            let metadata = self.catalog.metadata(&connection, &id, None, &known);
            let width = presets::embedding_width(&connection.adapter, &connection.endpoint, &id);
            let window = match language {
                true => Some(self.window(&connection, &id, &params, sizing, &known).await),
                false => None,
            };
            listed.push(ene_rpc::ModelInfo {
                settings: role.map_or_else(Vec::new, |role| {
                    fields(
                        role,
                        &self.catalog.reasoning_levels(&connection, &id),
                        width,
                    )
                }),
                image_input: metadata.image_input,
                embedding_dimensions: width,
                context_window: window.map_or(0, |window| window.tokens),
                context_source: window
                    .map_or(ene_rpc::ContextSource::Unspecified, |window| {
                        window.source.rpc()
                    })
                    .into(),
                id,
                ..Default::default()
            });
        }
        Ok(listed)
    }

    /// The context window `model` is used with on `connection`, and where the
    /// host learned it: the number on the assignment, what the connection's
    /// server reports, the catalog's, then the default.
    async fn window(
        &self,
        connection: &Connection,
        model: &str,
        params: &ene_rpc::ModelParams,
        sizing: Option<context::Sizing<'_>>,
        known: &catalog::ModelIndex,
    ) -> context::Resolved {
        // A listing resolves no window for the connection itself, whose
        // selection names no model.
        if model.is_empty() {
            return context::resolve(params.context_window, None, None);
        }
        let row = self.catalog.context_window(connection, model);
        // A vendor the catalog maps is answered by its own row; a model only
        // some other provider lists, which is what a gateway serves, is looked
        // for by id.
        let catalog = match row {
            Some(window) => Some(window),
            None if catalog::vendor(connection).is_none() => known.window(model),
            None => None,
        };
        let endpoint = match sizing {
            Some(sizing) => sizing.endpoint(model).await,
            None => None,
        };
        context::resolve(params.context_window, endpoint, catalog)
    }

    pub(crate) async fn verify_openrouter_key(&self, model: &Model) -> Result<()> {
        use rig_core::http_client::HttpClientExt as _;
        if model.connection.adapter != "openrouter" {
            return Ok(());
        }
        let request = http::Request::get(format!("{}/key", model.endpoint));
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            model.http.send(request.body(bytes::Bytes::new())?),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(status_error(None))?;
        match response.status() {
            status if status.is_success() => Ok(()),
            status => Err(status_error(Some(status)).into()),
        }
    }
}

impl Model {
    /// Routes this model's prompt cache to `companion`'s conversation, so one
    /// companion's prefix is never looked up under another's.
    pub(crate) fn cached_for(mut self, companion: &str) -> Self {
        self.cache_key = format!("{companion}:{}", role_name(&self.selection));
        self
    }

    /// The portable generation options every request of this model carries.
    fn options(&self) -> GenerationOptions {
        let options = GenerationOptions::default()
            .cache(CacheRetention::Short)
            .cache_key(self.cache_key.clone())
            .on_unsupported(OnUnsupported::Ignore);
        match reasoning(Some(self.params.effort())) {
            Some(reasoning) => options.reasoning(reasoning),
            None => options,
        }
    }

    /// The name a trace reports this model's protocol by.
    pub(crate) fn protocol(&self) -> &'static str {
        match &self.adapter {
            Adapter::Plugin(_) => "plugin",
            Adapter::Voicevox => "voicevox",
            Adapter::Local(..) => "local",
            Adapter::Native(native) if matches!(native.config, ProviderConfig::Gemini(_)) => {
                "gemini"
            }
            _ => "openai",
        }
    }

    pub(crate) fn openai(&self) -> Result<OpenAI> {
        match &self.adapter {
            Adapter::Compatible(client) | Adapter::Raw(client) | Adapter::Local(_, client) => {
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

    fn completion(&self) -> Result<rig_core::DynModel<rig_core::operation::Completion>> {
        let model = &self.selection.model;
        match &self.adapter {
            Adapter::Native(native) => {
                let http = self.http.clone();
                let facts = Catalog::builtin().facts(native.provider, model);
                Ok(native.config.completion_model(model, http, facts))
            }
            _ => {
                let client = self.openai()?;
                Ok(match CompatibleApi::of(&self.connection)? {
                    CompatibleApi::Chat => client.chat(model).erase(),
                    CompatibleApi::Responses => client.responses(model).erase(),
                })
            }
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
        let mut request = CompletionRequest::new(input).options(self.options());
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

    /// The voices this model speaks in; none when it names no list, so any
    /// voice may be typed.
    /// The speakers this speech model offers and the settings a voice may
    /// carry. Only VOICEVOX lists its speakers; any other engine takes the
    /// speaker's name as it is typed. Every engine also takes how a spoken
    /// reply is written, which its voice may change.
    pub(crate) async fn voices(&self) -> Result<ene_rpc::VoiceCatalog> {
        let text = |key: &str, label: &str, default: &str| ene_rpc::SettingField {
            key: key.into(),
            label: label.into(),
            r#type: ene_rpc::setting_field::Type::Text.into(),
            default_value: default.into(),
            ..Default::default()
        };
        let mut catalog = match self.adapter {
            Adapter::Voicevox => ene_rpc::VoiceCatalog {
                voices: crate::voice::voicevox::voices(self).await?,
                speed: true,
                settings: crate::voice::voicevox::settings(),
                ..Default::default()
            },
            Adapter::Plugin(_) => ene_rpc::VoiceCatalog {
                custom_voice: true,
                speed: true,
                ..Default::default()
            },
            _ if self.gemini().is_some() => ene_rpc::VoiceCatalog {
                custom_voice: true,
                ..Default::default()
            },
            _ => ene_rpc::VoiceCatalog {
                custom_voice: true,
                speed: true,
                settings: vec![text("instructions", "話し方の指示", "")],
                ..Default::default()
            },
        };
        catalog.settings.extend([
            text(
                "speech_guide",
                "発言の書き方の指示（対話モデルに渡す）",
                ene_core::speech_guide::PLAIN_TEXT,
            ),
            text(
                "speech_markup",
                "表示から除く書き方（angle・square・emoji をカンマ区切り）",
                "",
            ),
        ]);
        Ok(catalog)
    }

    pub(crate) async fn models(&self) -> Result<Vec<String>> {
        match &self.adapter {
            Adapter::Plugin(plugin) => return plugin.models().await,
            // An engine is its one model; its speakers are voices.
            Adapter::Voicevox => return Ok(vec!["voicevox".into()]),
            _ => {}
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

    /// Embeds stored text: memories, documents and probes.
    pub(crate) async fn embed(
        &self,
        inputs: Vec<String>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>> {
        self.embed_as(inputs, false, cancel).await
    }

    /// Embeds a search query, which some models expect worded apart from the
    /// documents it is compared with.
    pub(crate) async fn embed_query(
        &self,
        inputs: Vec<String>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>> {
        self.embed_as(inputs, true, cancel).await
    }

    async fn embed_as(
        &self,
        mut inputs: Vec<String>,
        query: bool,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>> {
        if let Adapter::Local(..) = self.adapter
            && let Some(spec) = crate::local::catalog::spec(&self.selection.model)
        {
            let prefix = if query {
                spec.query_prefix
            } else {
                spec.document_prefix
            };
            if !prefix.is_empty() {
                for input in &mut inputs {
                    input.insert_str(0, prefix);
                }
            }
        }
        // The operator may pin the width a model should answer with; zero means
        // the provider decides, and recall reads the width from the answer.
        let dimensions = usize::try_from(self.params.dimensions()).unwrap_or(0);
        let pinned = (dimensions > 0).then_some(dimensions);
        let count = inputs.len();
        let vectors: Vec<Vec<f64>> = if let Adapter::Plugin(plugin) = &self.adapter {
            plugin
                .embed(&self.selection.model, inputs, dimensions, cancel)
                .await?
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

    /// How many tokens of a prompt this model may be given: what its window
    /// holds, less what a reply may take, and no more than it reads at once.
    pub(crate) fn budget(&self) -> usize {
        let input = self.input_limit.unwrap_or(context::DEFAULT_CONTEXT_WINDOW);
        let available = if self.metadata.context_window > 0 {
            let reserve = self
                .output_limit()
                .unwrap_or(1024)
                .min(u64::from(self.metadata.context_window / 4)) as u32;
            input.min(self.metadata.context_window.saturating_sub(reserve))
        } else {
            input
        };
        available as usize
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

#[cfg(test)]
mod windows {
    use super::*;

    /// A stub server answering an OpenAI model list with `body`, as the
    /// gateway a work model is reached on would.
    async fn gateway(body: serde_json::Value) -> Result<(String, tokio::task::JoinHandle<()>)> {
        let router = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move || {
                let body = body.clone();
                async move { axum::Json(body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _served: std::io::Result<()> = axum::serve(listener, router).await;
        });
        Ok((base, server))
    }

    /// The window a language model is used with, in the order the host tries:
    /// the person's number, what the server reports, the catalog's, then the
    /// default.
    #[tokio::test]
    async fn a_gateway_sizes_its_model_and_a_typed_number_overrules_it() -> Result<()> {
        let (base, server) = gateway(serde_json::json!({"data":[
            {"id":"deepseek-v4.1-flash-1017","context_length":131072}
        ]}))
        .await?;
        let state = tempfile::tempdir()?;
        let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
        let models = Models::new(db, state.path().to_owned())?;
        let assign = |params: &str| {
            models.model(
                ModelSelection {
                    role: ModelRole::Work.into(),
                    connection_id: "harbor".into(),
                    model: "deepseek-v4.1-flash-1017".into(),
                    params_json: params.into(),
                    ..Default::default()
                },
                Connection {
                    id: "harbor".into(),
                    revision: 1,
                    kind: ProviderKind::Model.into(),
                    adapter: "openai-compatible".into(),
                    endpoint: format!("{base}/v1"),
                    enabled: true,
                    ..Default::default()
                },
            )
        };
        // No vendor maps this connection, so its own list is what sizes the
        // model: room for the tool definitions a work run carries, where the
        // default would have refused the run.
        let sized = assign("").await?;
        assert_eq!(sized.metadata.context_window, 131_072);
        assert_eq!(sized.metadata.context_source, context::Source::Endpoint);
        assert_eq!(sized.budget(), 131_072 - 1_024);
        assert!(sized.budget() > 23_000);
        // The number a person typed wins over everything.
        let typed = assign(r#"{"context_window":32768}"#).await?;
        assert_eq!(typed.metadata.context_window, 32_768);
        assert_eq!(typed.metadata.context_source, context::Source::Manual);
        assert_eq!(typed.budget(), 32_768 - 1_024);
        server.abort();
        Ok(())
    }

    /// A server that names no window, and one that answers nothing at all,
    /// leave the default standing.
    #[tokio::test]
    async fn a_silent_server_leaves_the_default_window() -> Result<()> {
        let (base, server) = gateway(serde_json::json!({"data":[{"id":"silent"}]})).await?;
        let state = tempfile::tempdir()?;
        let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
        let models = Models::new(db, state.path().to_owned())?;
        let assign = |id: &str, endpoint: String| {
            let id = id.to_owned();
            models.model(
                ModelSelection {
                    role: ModelRole::Work.into(),
                    connection_id: id.clone(),
                    model: "silent".into(),
                    ..Default::default()
                },
                Connection {
                    id,
                    revision: 1,
                    kind: ProviderKind::Model.into(),
                    adapter: "openai-compatible".into(),
                    endpoint,
                    enabled: true,
                    ..Default::default()
                },
            )
        };
        let silent = assign("harbor", format!("{base}/v1")).await?;
        assert_eq!(
            silent.metadata.context_window,
            context::DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(silent.metadata.context_source, context::Source::Default);
        assert_eq!(
            silent.budget(),
            context::DEFAULT_CONTEXT_WINDOW as usize - 1_024
        );
        // A server that answers nothing at all costs the default too.
        let (unrouted, unreachable) = gateway(serde_json::json!({})).await?;
        let answered = assign("quiet", format!("{unrouted}/v1")).await?;
        assert_eq!(
            answered.metadata.context_window,
            context::DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(answered.metadata.context_source, context::Source::Default);
        // A model that reads no context is never asked about.
        let embedded = models
            .model(
                ModelSelection {
                    role: ModelRole::Embedding.into(),
                    connection_id: "harbor".into(),
                    model: "silent".into(),
                    ..Default::default()
                },
                Connection {
                    id: "harbor".into(),
                    revision: 1,
                    kind: ProviderKind::Model.into(),
                    adapter: "openai-compatible".into(),
                    endpoint: format!("{base}/v1"),
                    enabled: true,
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(embedded.metadata.context_source, context::Source::Default);
        server.abort();
        unreachable.abort();
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn openai_is_rigs_native_provider_and_compatible_servers_name_their_api() -> Result<()> {
    let state = tempfile::tempdir()?;
    let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
    let models = Models::new(db, state.path().to_owned())?;
    let model = |adapter: &str, endpoint: &str, options: &str| {
        models.model(
            ModelSelection {
                role: ModelRole::Dialogue.into(),
                model: "gpt-6-luna".into(),
                ..Default::default()
            },
            Connection {
                kind: ProviderKind::Model.into(),
                adapter: adapter.into(),
                endpoint: endpoint.into(),
                options_json: options.into(),
                enabled: true,
                ..Default::default()
            },
        )
    };
    // OpenAI keeps its native provider wherever its URL points, such as a
    // proxy that mirrors it.
    for endpoint in [
        "https://api.openai.com/v1",
        "https://openai-proxy.example/v1",
    ] {
        let official = model("openai", endpoint, "").await?;
        assert!(
            matches!(
                &official.adapter,
                Adapter::Native(native) if matches!(native.config, ProviderConfig::OpenAi(_))
            ),
            "{endpoint}"
        );
    }
    let local = "http://127.0.0.1:18765/v1";
    let compatible = model("openai-compatible", local, "").await?;
    assert!(matches!(compatible.adapter, Adapter::Compatible(_)));
    for (options, api) in [
        ("", CompatibleApi::Chat),
        (r#"{"api":"chat"}"#, CompatibleApi::Chat),
        (r#"{"api":"responses"}"#, CompatibleApi::Responses),
    ] {
        let connection = model("openai-compatible", local, options).await?.connection;
        assert_eq!(CompatibleApi::of(&connection)?, api, "{options}");
    }
    let unknown = model("openai-compatible", local, r#"{"api":"soap"}"#).await?;
    assert!(CompatibleApi::of(&unknown.connection).is_err());
    // Sakura fixes its own API, whatever the options say.
    let sakura = model(
        "sakura",
        "https://api.ai.sakura.ad.jp/v1",
        r#"{"api":"responses"}"#,
    )
    .await?
    .connection;
    assert_eq!(CompatibleApi::of(&sakura)?, CompatibleApi::Chat);
    Ok(())
}

/// The settings a model takes in `role`: how deeply it reasons when it offers
/// levels, the width an embedding returns, and the language speech is heard
/// in. Each is saved under its key in the assignment's `params_json`.
pub(crate) fn fields(
    role: ModelRole,
    levels: &[ReasoningEffort],
    dimensions: u32,
) -> Vec<ene_rpc::SettingField> {
    use ene_rpc::{SettingChoice, SettingField, setting_field::Type};
    const EFFORTS: [(ReasoningEffort, &str, &str); 7] = [
        (ReasoningEffort::Off, "off", "オフ"),
        (ReasoningEffort::Minimal, "minimal", "最小"),
        (ReasoningEffort::Low, "low", "低"),
        (ReasoningEffort::Medium, "medium", "中"),
        (ReasoningEffort::High, "high", "高"),
        (ReasoningEffort::Xhigh, "xhigh", "特高"),
        (ReasoningEffort::Max, "max", "最大"),
    ];
    let choice = |value: &str, label: &str| SettingChoice {
        value: value.into(),
        label: label.into(),
        ..Default::default()
    };
    let mut fields = Vec::new();
    if role.reasons() && !levels.is_empty() {
        fields.push(SettingField {
            key: "reasoning_effort".into(),
            label: "推論の深さ".into(),
            r#type: Type::Choice.into(),
            choices: std::iter::once(choice("", "既定"))
                .chain(
                    EFFORTS
                        .iter()
                        .filter(|(effort, ..)| levels.contains(effort))
                        .map(|(_, value, label)| choice(value, label)),
                )
                .collect(),
            ..Default::default()
        });
    }
    if role == ModelRole::Embedding {
        fields.push(SettingField {
            key: "dimensions".into(),
            label: "次元数".into(),
            r#type: Type::Number.into(),
            default_value: if dimensions == 0 {
                String::new()
            } else {
                dimensions.to_string()
            },
            ..Default::default()
        });
    }
    if role == ModelRole::Transcription {
        fields.push(SettingField {
            key: "language".into(),
            label: "言語（例: ja）".into(),
            r#type: Type::Text.into(),
            ..Default::default()
        });
    }
    fields
}
