//! Models: what the host knows about each, and one request to any of them, whoever
//! provides it.

pub(crate) mod adapters;
mod assignment;
pub(crate) mod catalog;
mod context;
pub(crate) mod presets;
mod protocol;
mod server;
mod settings;
pub(crate) use assignment::Assignment;
pub(crate) use protocol::SampleStream;
pub(crate) use server::Server;
pub(crate) use settings::Settings;

use crate::{
    connection::{check_endpoint, incomplete},
    credentials::Credentials,
    error::{Reason, invalid, reject, status_error},
    local::{Endpoint, Local, catalog::Engine},
    plugins::Plugins,
    voice::Voice,
};
use adapters::{Adapter, Spoken};
use anyhow::{Result, ensure};
use ene_rpc::{
    Connection, ModelKind, ModelProvider, ModelSelection, SettingField, model_provider::At,
    model_selection::Role as ModelRole,
};
use protocol::{Protocol, Raw, Rig};
use rig_core::completion::{
    CacheRetention, CompletionRequest, CompletionResponse, GenerationOptions, Message,
    OnUnsupported,
};
use rig_core::error::ProviderError;
use rig_core::message::{DocumentSourceKind, Image, ImageMediaType, UserContent};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Where Sakura serves its speech API, which is a VOICEVOX engine's protocol.
const TTS_PATH: &str = "/tts/v1";

/// The most tokens the host asks one reply for.
const LONGEST_REPLY: u32 = 4_096;

/// The failure one request to a provider ended with, as the host reports it.
///
/// Only a fixed word for the kind of failure and the status reach the log: a
/// provider's reply body can echo the request back.
pub(crate) fn provider_error(error: impl Into<ProviderError>) -> anyhow::Error {
    let error = error.into();
    // The kind tells a refused connection from a bad reply without the reply.
    let kind = match &error {
        ProviderError::Http(_) => "transport",
        ProviderError::Json(_) | ProviderError::Response(_) => "unreadable reply",
        ProviderError::ProviderResponse(_) => "error reply",
        ProviderError::InvalidAuthentication(_) => "authentication",
        _ => "other",
    };
    let status = match error {
        ProviderError::InvalidAuthentication(_) => Some(http::StatusCode::UNAUTHORIZED),
        ProviderError::ProviderResponse(response) => response.status,
        _ => None,
    };
    tracing::warn!(status = ?status, kind, "provider request failed");
    status_error(status).into()
}

/// The models of every connection: what the host knows about them, and how it
/// reaches them.
#[derive(Clone)]
pub(crate) struct Models(Arc<Inner>);

struct Inner {
    http: reqwest::Client,
    catalog: catalog::ModelCatalog,
    /// The keys of the connections, read once per connection and revision.
    credentials: Credentials,
    /// The plugins some connections reach a provider of.
    plugins: Plugins,
    /// The runtime of the host's own models.
    local: Local,
    /// What each connection's own server last reported its models' context
    /// windows to be, so a turn does not ask again.
    windows: context::Reported,
}

#[derive(Clone)]
pub(crate) struct Model {
    pub(crate) selection: ModelSelection,
    /// The provider this model is reached at, as the connection described it.
    pub(crate) provider: ModelProvider,
    /// The way this model is spoken to, and the server it is spoken to through.
    protocol: Protocol,
    /// What the assignment says about this model, read once from its settings.
    pub(crate) settings: Settings,
    /// Whether a screen frame may be sent with a request.
    reads_pictures: bool,
    limits: Limits,
    /// Where the provider keeps this model's prompt cache: the role, under the
    /// companion whose conversation it serves.
    cache_key: String,
}

/// How much one request to a model may carry, in tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    /// What the prompt may take.
    prompt: u32,
    /// What the reply may take.
    reply: u32,
}

impl Limits {
    /// The reply gets what the model can say, up to a quarter of the window, and the
    /// prompt what is left of it, within what the model reads at once.
    fn of(window: u32, facts: &catalog::Facts) -> Self {
        let longest = facts.output.unwrap_or(LONGEST_REPLY).min(LONGEST_REPLY);
        let reply = longest.min(window / 4).max(1);
        let left = window.saturating_sub(reply);
        Self {
            prompt: facts.input.unwrap_or(left).min(left),
            reply,
        }
    }
}

/// A screen frame as a request carries it.
pub(crate) fn picture(frame: &ene_rpc::ScreenFrame) -> Image {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    Image {
        data: DocumentSourceKind::Base64(STANDARD.encode(&frame.jpeg)),
        media_type: Some(ImageMediaType::JPEG),
        ..Default::default()
    }
}

/// The provider a connection reaches models at, and its row of the adapter table.
pub(crate) fn provider_of(connection: &Connection) -> Result<(Adapter, &ModelProvider)> {
    let provider = connection
        .model()
        .ok_or_else(|| invalid("connection cannot serve this model role"))?;
    let adapter =
        Adapter::parse(&provider.adapter).ok_or_else(|| invalid("unknown provider adapter"))?;
    Ok((adapter, provider))
}

impl Models {
    pub(crate) fn new(credentials: Credentials, plugins: Plugins, local: Local) -> Result<Self> {
        let http = crate::net::client_builder()
            .timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self(Arc::new(Inner {
            http,
            catalog: catalog::ModelCatalog::default(),
            credentials,
            plugins,
            local,
            windows: context::Reported::default(),
        })))
    }

    /// Reads `catalog` as what the host downloaded, so a test names its own rows.
    #[cfg(test)]
    pub(crate) fn hold(&self, catalog: rig_core::catalog::Catalog) {
        self.0.catalog.hold(catalog);
    }

    /// Keeps what the host knows about public models up to date until it stops.
    pub(crate) async fn follow_catalog(&self, stop: CancellationToken) {
        self.0.catalog.refresh(&self.0.http, stop).await;
    }

    /// Refuses an assignment its connection cannot serve, or that says something
    /// about its model the model does not take.
    pub(crate) fn check(&self, connection: &Connection, selection: &ModelSelection) -> Result<()> {
        // An agent is the harness a work role runs, and reaches a model by itself.
        if connection.agent().is_some() && selection.role == ModelRole::Work {
            return Ok(());
        }
        crate::settings::check(&self.declared(connection, selection)?, &selection.settings)
    }

    /// What may be said about a model: by an assignment of it, and by a voice when
    /// it speaks.
    ///
    /// The connection's server is asked how long the model's context is, and none
    /// of the host's own is started for it. An agent reaches a model by itself, so
    /// nothing may be said about one here.
    pub(crate) async fn describe(
        &self,
        connection: Connection,
        selection: &ModelSelection,
    ) -> Result<ene_rpc::ModelSettings> {
        if connection.agent().is_some() {
            return Ok(ene_rpc::ModelSettings::default());
        }
        let (adapter, provider) = provider_of(&connection)?;
        let role = selection.role.as_known().unwrap_or_default();
        if role.kind() == Some(ModelKind::Language)
            && let Ok(protocol) = self.protocol(&connection, role, None).await
        {
            self.learn_window(&connection, &protocol, &selection.model)
                .await;
        }
        let voice = if role == ModelRole::Synthesis {
            let mut voice = self.voice(adapter, provider, &selection.model).await?;
            voice.extend(crate::voice::guide_settings());
            voice
        } else {
            Vec::new()
        };
        Ok(ene_rpc::ModelSettings {
            settings: self.declared(&connection, selection)?,
            voice,
            ..Default::default()
        })
    }

    /// What a voice may say to the engine of a speech model: what its adapter
    /// declares, unless the plugin that brings the engine knows better.
    async fn voice(
        &self,
        adapter: Adapter,
        provider: &ModelProvider,
        model: &str,
    ) -> Result<Vec<SettingField>> {
        let declared = match provider.plugin() {
            Some(plugin) => self.0.plugins.voice(plugin).await?,
            None => Vec::new(),
        };
        Ok(if declared.is_empty() {
            adapter.voice(model)
        } else {
            declared
        })
    }

    /// The fields an assignment may hold, declared from what the host already
    /// knows: this runs on the actor too, where no request may wait.
    fn declared(
        &self,
        connection: &Connection,
        selection: &ModelSelection,
    ) -> Result<Vec<SettingField>> {
        let (adapter, _) = provider_of(connection)?;
        let role = selection.role.as_known().unwrap_or_default();
        let facts = self.facts(adapter, &selection.model);
        let window = self.window(connection, &selection.model, None);
        Ok(settings::fields(
            role,
            adapter,
            &selection.model,
            &facts,
            window,
        ))
    }

    /// What an assignment says about its model.
    fn settings(&self, connection: &Connection, selection: &ModelSelection) -> Result<Settings> {
        let (adapter, _) = provider_of(connection)?;
        let facts = self.facts(adapter, &selection.model);
        let declared = self.declared(connection, selection)?;
        Ok(Settings::of(&declared, &facts, &selection.settings))
    }

    /// Reaches the model a selection names on its connection, starting the server
    /// of one the host runs itself.
    pub(crate) async fn model(
        &self,
        selection: ModelSelection,
        connection: Connection,
    ) -> Result<Model> {
        if !connection.enabled {
            return Err(reject(Reason::ProviderDisabled));
        }
        let (adapter, provider) = provider_of(&connection)?;
        let role = selection.role.as_known().unwrap_or_default();
        let running = match adapter.spoken {
            Spoken::Local => Some(self.0.local.serve(&selection.model, role).await?),
            _ => None,
        };
        let protocol = self.protocol(&connection, role, running).await?;
        let settings = self.settings(&connection, &selection)?;
        if settings.window.is_none() && role.kind() == Some(ModelKind::Language) {
            self.learn_window(&connection, &protocol, &selection.model)
                .await;
        }
        let window = self.window(&connection, &selection.model, settings.window);
        let facts = self.facts(adapter, &selection.model);
        tracing::debug!(model = %selection.model, ?window, "model context window");
        Ok(Model {
            cache_key: role.name().to_owned(),
            // The person's answer wins either way.
            reads_pictures: settings.pictures.unwrap_or(facts.pictures),
            limits: Limits::of(window.tokens, &facts),
            provider: provider.clone(),
            settings,
            selection,
            protocol,
        })
    }

    /// How the models of a connection are spoken to in `role`: through the server
    /// they are reached at, which is `running` for one the host started.
    async fn protocol(
        &self,
        connection: &Connection,
        role: ModelRole,
        running: Option<Endpoint>,
    ) -> Result<Protocol> {
        let (adapter, provider) = provider_of(connection)?;
        let speech = role == ModelRole::Synthesis;
        // The host's own servers take the key the host gave them.
        let (base, key) = match &running {
            Some(running) => (running.base(), running.key.clone()),
            None => {
                let mut base = self.address(provider).await?;
                if adapter.spoken == Spoken::Sakura && speech {
                    base.set_path(TTS_PATH);
                }
                let key = self.0.credentials.key(connection).await?;
                (base.to_string(), key)
            }
        };
        let spec = running.as_ref().map(|running| running.spec);
        let http = self.0.http.clone();
        let server = Server::new(adapter, &base, key.as_deref(), http, running)?;
        let voice = if speech {
            self.voice(adapter, provider, "").await?
        } else {
            Vec::new()
        };
        let rig = |rig| Protocol::Rig(Box::new(rig));
        Ok(match adapter.spoken {
            Spoken::Voicevox => Protocol::Voicevox(server),
            Spoken::Raw => Protocol::Raw(Raw::new(server, provider)),
            Spoken::Sakura if speech => Protocol::Voicevox(server),
            Spoken::Sakura => rig(Rig::sakura(server)),
            Spoken::Native { vendor, key_check } => {
                rig(Rig::native(server, vendor, key_check, voice)?)
            }
            Spoken::Local if spec.is_some_and(|spec| spec.engine == Engine::Voicevox) => {
                Protocol::Voicevox(server)
            }
            Spoken::Compatible | Spoken::Local => {
                rig(Rig::compatible(server, provider, spec, voice))
            }
        })
    }

    /// The address a provider answers at. One a plugin brings runs once this is
    /// known.
    async fn address(&self, provider: &ModelProvider) -> Result<url::Url> {
        let (plugins, credentials) = (&self.0.plugins, &self.0.credentials);
        match &provider.at {
            Some(At::Endpoint(url)) => check_endpoint(url),
            Some(At::Plugin(plugin)) => check_endpoint(&plugins.reach(credentials, plugin).await?),
            None => Err(incomplete()),
        }
    }

    /// The models a connection offers for `role`, in the order its server lists them.
    pub(crate) async fn list(
        &self,
        role: ModelRole,
        connection: Connection,
    ) -> Result<Vec<ene_rpc::ModelInfo>> {
        let (adapter, _) = provider_of(&connection)?;
        if adapter.spoken == Spoken::Local {
            return Ok(self.0.local.models(role).await);
        }
        let protocol = self.protocol(&connection, role, None).await?;
        let ids = protocol.models().await?.into_iter();
        Ok(ids
            .map(|id| ene_rpc::ModelInfo {
                id,
                ..Default::default()
            })
            .collect())
    }

    /// The voices a speech model speaks in, which starts the engine of one the
    /// host runs itself: only a running one knows them.
    pub(crate) async fn voices(
        &self,
        selection: ModelSelection,
        connection: Connection,
    ) -> Result<Vec<ene_rpc::VoiceInfo>> {
        self.model(selection, connection)
            .await?
            .protocol
            .voices()
            .await
    }

    /// Asks the connection's server how long the context of `model` is, unless it
    /// already said. Only a server on OpenAI's protocol can be asked.
    async fn learn_window(&self, connection: &Connection, protocol: &Protocol, model: &str) {
        let compatible = provider_of(connection).is_ok_and(|(adapter, _)| adapter.is_compatible());
        if let Protocol::Rig(rig) = protocol
            && compatible
        {
            self.0.windows.ask(connection, rig.server(), model).await;
        }
    }

    /// What is known about `model` on a connection of `adapter`.
    fn facts(&self, adapter: Adapter, model: &str) -> catalog::Facts {
        let vendor = match adapter.spoken {
            Spoken::Local => {
                let spec = crate::local::catalog::spec(model);
                return spec.map_or_else(Default::default, Into::into);
            }
            Spoken::Native { vendor, .. } => Some(vendor),
            _ => None,
        };
        self.0.catalog.facts(vendor, model)
    }

    /// The window `model` is used with, and who said so: the person who `typed` a
    /// number, the connection's server, or what is known about the model.
    fn window(&self, connection: &Connection, model: &str, typed: Option<u32>) -> context::Window {
        let known = provider_of(connection)
            .ok()
            .and_then(|(adapter, _)| self.facts(adapter, model).window);
        context::Window::of(typed, self.0.windows.window(connection, model), known)
    }
}

impl Model {
    /// The portable generation options every request of this model carries.
    pub(crate) fn options(&self) -> GenerationOptions {
        let options = GenerationOptions::default()
            .cache(CacheRetention::Short)
            .cache_key(self.cache_key.clone())
            .on_unsupported(OnUnsupported::Ignore);
        match self.settings.depth {
            Some(depth) => options.reasoning(depth),
            None => options,
        }
    }

    /// One generation, forwarding its text as it arrives when a listener is
    /// listening: the deltas of one reply add up to the whole of it.
    pub(crate) async fn reply(
        &self,
        request: &CompletionRequest,
        written: Option<&mpsc::UnboundedSender<String>>,
    ) -> Result<CompletionResponse> {
        self.protocol
            .reply(&self.selection.model, request, written)
            .await
    }

    async fn complete(&self, request: CompletionRequest) -> Result<CompletionResponse> {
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
        if let Some(frame) = frame.filter(|_| self.reads_pictures)
            && let Some(Message::User { content }) =
                request.chat_history.last_mut().map(Arc::make_mut)
        {
            content.push(UserContent::Image(picture(frame)));
        }
        request
            .chat_history
            .insert(0, Arc::new(Message::system(system)));
        request.max_tokens = Some(self.limits.reply.into());
        let output = self.complete(request).await?.text();
        ensure!(!output.trim().is_empty(), "provider returned no text");
        Ok(output)
    }

    /// Embeds stored text: memories, documents and probes.
    pub(crate) async fn embed(&self, inputs: Vec<String>) -> Result<Vec<Vec<f64>>> {
        self.embed_as(inputs, false).await
    }

    /// Embeds a search query, which some models expect worded apart from the
    /// documents it is compared with.
    pub(crate) async fn embed_query(&self, inputs: Vec<String>) -> Result<Vec<Vec<f64>>> {
        self.embed_as(inputs, true).await
    }

    async fn embed_as(&self, inputs: Vec<String>, query: bool) -> Result<Vec<Vec<f64>>> {
        // A width nobody pinned is the provider's to decide, and recall reads it
        // from the answer.
        let pinned = self.settings.dimensions;
        let count = inputs.len();
        let vectors = self
            .protocol
            .embed(&self.selection.model, inputs, query, pinned)
            .await?;
        validate_embeddings(&vectors, count, pinned)?;
        Ok(vectors)
    }

    /// One sentence of speech, in the pieces the engine produces it in.
    pub(crate) fn samples<'a>(&'a self, text: &'a str, voice: &'a Voice) -> SampleStream<'a> {
        self.protocol
            .samples(&self.selection.model, &self.settings, text, voice)
    }

    /// Whether the engine takes a whole utterance as it is written, which
    /// [`Self::converse`] then tells it.
    pub(crate) fn converses(&self) -> bool {
        self.protocol.converses()
    }

    /// A whole utterance, told as its `sentences` are written and heard as the
    /// engine speaks it.
    pub(crate) fn converse<'a>(
        &'a self,
        sentences: mpsc::UnboundedReceiver<String>,
        voice: &'a Voice,
    ) -> SampleStream<'a> {
        self.protocol
            .converse(&self.selection.model, &self.settings, sentences, voice)
    }

    /// Loads the style one voice needs before the first sentence arrives.
    pub(crate) async fn warm(&self, voice: &Voice) {
        self.protocol.warm(voice).await;
    }

    /// What was said in `pcm`, which is at the rate transcription engines expect.
    pub(crate) async fn transcribe(&self, pcm: &[u8]) -> Result<String> {
        self.protocol
            .transcribe(&self.selection.model, &self.settings, pcm)
            .await
    }

    /// How many tokens of a prompt this model may be given.
    pub(crate) fn budget(&self) -> usize {
        self.limits.prompt as usize
    }

    /// The most tokens one reply of this model may take.
    pub(crate) fn reply_limit(&self) -> u64 {
        self.limits.reply.into()
    }

    /// Whether a screen frame may be sent with a request.
    pub(crate) fn reads_pictures(&self) -> bool {
        self.reads_pictures
    }
}

/// The vectors an embedding model answered with, refused unless it answered
/// every input with one finite vector, all of them in one space of the width
/// the operator pinned when they pinned one.
fn validate_embeddings(vectors: &[Vec<f64>], count: usize, pinned: Option<usize>) -> Result<()> {
    let width = vectors.first().map_or(0, Vec::len);
    ensure!(
        count == vectors.len()
            && (1..=8192).contains(&width)
            && pinned.is_none_or(|n| n == width)
            && vectors
                .iter()
                .all(|v| v.len() == width && v.iter().all(|x| (*x as f32).is_finite())),
        "invalid embedding response"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        local,
        testing::{answers, connection_to, models, provider, selection, serve},
    };
    use anyhow::Context as _;
    use axum::{Json, Router, routing::get};
    use catalog::Facts;
    use context::{Source, Window};
    use serde_json::{Value, json};

    /// A gateway which lists `models`, and a connection to it.
    async fn gateway(models: Value) -> Result<(impl Sized, Connection)> {
        let list = async move || Json(json!({"data": models}));
        let (serving, base) = serve(Router::new().route("/v1/models", get(list))).await?;
        let provider = provider("openai-compatible", &format!("{base}/v1"));
        Ok((serving, connection_to("harbor", provider)))
    }

    #[tokio::test]
    async fn a_gateway_sizes_its_model_and_a_typed_number_overrules_it() -> Result<()> {
        let listed = json!([{"id": "deepseek-v4.1-flash-1017", "context_length": 131_072}]);
        let (_serving, connection) = gateway(listed).await?;
        let models = models().await?;
        let chosen = selection(ModelRole::Work, "harbor", "deepseek-v4.1-flash-1017");
        // The rows the id is filed under name a reply limit, so that much of the
        // window is kept for one.
        let sized = models.model(chosen.clone(), connection.clone()).await?;
        assert_eq!(sized.budget(), 131_072 - 4_096);
        let typed = ModelSelection {
            settings: answers(&[("context_window", "32768")]),
            ..chosen
        };
        let typed = models.model(typed, connection).await?;
        assert_eq!(typed.budget(), 32_768 - 4_096);
        Ok(())
    }

    #[tokio::test]
    async fn a_server_that_names_no_window_leaves_the_default() -> Result<()> {
        let models = models().await?;
        let default =
            Limits::of(context::DEFAULT_CONTEXT_WINDOW, &Facts::default()).prompt as usize;
        for listed in [json!([{"id": "silent"}]), Value::Null] {
            let (_serving, connection) = gateway(listed).await?;
            let chosen = selection(ModelRole::Work, "harbor", "silent");
            let silent = models.model(chosen, connection).await?;
            assert_eq!(silent.budget(), default);
        }
        Ok(())
    }

    /// A turn cannot wait for the server, so it sizes its history from what the
    /// server told the last time it was asked, and the settings show the same.
    #[tokio::test]
    async fn a_window_is_known_once_its_server_told_it() -> Result<()> {
        let listed = json!([{"id": "gateway-model", "context_length": 128_000}]);
        let (_serving, connection) = gateway(listed).await?;
        let models = models().await?;
        let window = || models.window(&connection, "gateway-model", None);
        assert_eq!(window().source, Source::Default);
        let chosen = selection(ModelRole::Work, "harbor", "gateway-model");
        let shown = models.describe(connection.clone(), &chosen).await?.settings;
        let told = Window {
            tokens: 128_000,
            source: Source::Endpoint,
        };
        assert_eq!(window(), told);
        let field = shown.iter().find(|field| field.key == "context_window");
        let field = field.context("a language role names its window")?;
        assert_eq!(field.default_value, "128000");
        Ok(())
    }

    /// What a voice may say is known without its engine: describing one of the
    /// host's own speech models starts nothing, and only a speech model has any.
    #[tokio::test]
    async fn a_voice_is_described_without_its_engine() -> Result<()> {
        let models = models().await?;
        let voice = async |role| -> Result<Vec<String>> {
            let chosen = selection(role, "local", "voicevox");
            let described = models.describe(local::connection(), &chosen).await?;
            Ok(described.voice.into_iter().map(|field| field.key).collect())
        };
        let known = [
            "speed",
            "pitch",
            "intonation",
            "volume",
            "speech_guide",
            "speech_markup",
        ];
        assert_eq!(voice(ModelRole::Synthesis).await?, known);
        assert_eq!(voice(ModelRole::Dialogue).await?, Vec::<String>::new());
        Ok(())
    }

    /// The prompt and the reply share the window, whatever the model could say.
    #[test]
    fn a_prompt_and_its_reply_fit_the_window_together() {
        let (input, output) = (Some(8_000), Some(1_000));
        for (window, input, output, prompt, reply) in [
            (32_768, None, None, 32_768 - 4_096, 4_096),
            // A model that says less leaves more to read.
            (32_768, None, output, 32_768 - 1_000, 1_000),
            // One that reads less than its window at once is given no more.
            (32_768, input, None, 8_000, 4_096),
            // A small window keeps three quarters for the prompt.
            (8_192, None, None, 8_192 - 2_048, 2_048),
        ] {
            let facts = Facts {
                input,
                output,
                ..Default::default()
            };
            assert_eq!(Limits::of(window, &facts), Limits { prompt, reply });
        }
    }

    /// Vectors that answer the wrong number of inputs, in more than one space, of
    /// a width nobody asked for, or with a value that is not finite, are refused
    /// before anything stores them.
    #[test]
    fn vectors_are_one_for_each_input_and_of_one_space() {
        assert!(validate_embeddings(&[vec![1., 2.]], 1, Some(2)).is_ok());
        for (vectors, count, pinned) in [
            (vec![], 1, None),
            (vec![vec![1.], vec![2.]], 1, None),
            (vec![vec![1.]], 1, Some(2)),
            (vec![vec![]], 1, None),
            (vec![vec![1.], vec![1., 2.]], 2, None),
            (vec![vec![0.; 8193]], 1, None),
            (vec![vec![f64::MAX]], 1, None),
            (vec![vec![f64::NAN]], 1, None),
        ] {
            assert!(validate_embeddings(&vectors, count, pinned).is_err());
        }
    }
}
