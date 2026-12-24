//! The servers Rig reaches: the providers it knows natively, and any server on
//! OpenAI's protocol, the host's own engines among them.

use super::{SampleStream, hearing, speaking};
use crate::{
    error::{invalid, status_error},
    local::catalog::Spec,
    model::{Settings, adapters::COMPATIBLE, provider_error, server::Server},
    settings::Values,
    voice::{Pcm, Voice, wav},
};
use anyhow::Result;
use ene_rpc::{ModelProvider, SettingField};
use futures_util::{StreamExt as _, stream::once};
use rig_core::{
    audio_generation::AudioGenerationRequestBuilder,
    catalog::{Catalog, ModelFacts},
    completion::{CompletionRequest, CompletionResponse},
    providers::{
        gemini::GeminiConfig,
        openai::{OpenAIConfig, Route},
        registry::{ProviderConfig, ProviderId},
    },
};
use std::time::Duration;
use tokio::sync::mpsc;

/// Rig needs a key to build a request; the connection's HTTP client replaces it
/// with the real credential.
const PLACEHOLDER_KEY: &str = "placeholder";

/// How long checking an OpenRouter key may take.
const KEY_TIMEOUT: Duration = Duration::from_secs(10);

/// The voice Gemini speaks in when the character names none.
const GEMINI_VOICE: &str = "Kore";

/// What a provider that serves no such role is refused with.
const NOT_COMPATIBLE: &str = "role requires an OpenAI-compatible provider";

#[derive(Clone)]
pub(crate) struct Rig {
    server: Server,
    config: ProviderConfig,
    /// The catalog entry a native provider's models are filed under; a server on
    /// OpenAI's protocol has none.
    vendor: Option<ProviderId>,
    /// The path its models are listed only for a key it accepts, as OpenRouter's
    /// are.
    key_check: Option<&'static str>,
    /// The host's own model behind the server, when it is one: the dialect its
    /// engine hears in, and the wording its embedding model expects.
    local: Option<&'static Spec>,
    speech: Speech,
}

/// How a server on OpenAI's protocol speaks.
#[derive(Clone, Default)]
struct Speech {
    /// What a voice may say to it.
    voice: Vec<SettingField>,
    /// Whether it is told a whole utterance as it is written.
    streamed: bool,
}

impl Rig {
    /// A provider Rig speaks natively, on the server's own address.
    pub(crate) fn native(
        server: Server,
        vendor: &'static str,
        key_check: Option<&'static str>,
        voice: Vec<SettingField>,
    ) -> Result<Self> {
        let provider = ProviderId::catalog(vendor);
        let config = provider
            .and_then(|provider| provider.config(PLACEHOLDER_KEY))
            .ok_or_else(|| invalid("unknown provider adapter"))?
            .with_base_url(server.base());
        Ok(Self {
            server,
            config,
            vendor: provider,
            key_check,
            local: None,
            speech: Speech {
                voice,
                streamed: false,
            },
        })
    }

    /// A server on OpenAI's protocol.
    pub(crate) fn compatible(
        server: Server,
        provider: &ModelProvider,
        local: Option<&'static Spec>,
        voice: Vec<SettingField>,
    ) -> Self {
        let declared = COMPATIBLE.settings();
        let says = Values::of(&declared, &provider.settings);
        let route = match says.choice("api") {
            Some("responses") => Route::Responses,
            _ => Route::Chat,
        };
        let config = ProviderConfig::OpenAi(
            OpenAIConfig::new(PLACEHOLDER_KEY)
                .with_base_url(server.base())
                .with_route(route),
        );
        Self {
            server,
            config,
            vendor: None,
            key_check: None,
            local,
            speech: Speech {
                voice,
                streamed: says.choice("speech") == Some("stream"),
            },
        }
    }

    /// Sakura's own quirks: Chat Completions only, and an embedding reply that
    /// carries no usage and takes no width.
    pub(crate) fn sakura(server: Server) -> Self {
        use rig_core::providers::openai::wire::{Dialect, DimensionsField, Quirks};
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
        Self {
            config: ProviderConfig::OpenAi(
                OpenAIConfig::with_key(&dialect, PLACEHOLDER_KEY)
                    .with_base_url(server.base())
                    .with_route(Route::Chat),
            ),
            server,
            vendor: None,
            key_check: None,
            local: None,
            speech: Speech::default(),
        }
    }

    /// The server its models are reached at.
    pub(in crate::model) fn server(&self) -> &Server {
        &self.server
    }

    pub(super) async fn reply(
        &self,
        id: &str,
        request: &CompletionRequest,
        written: Option<&mpsc::UnboundedSender<String>>,
    ) -> Result<CompletionResponse> {
        let facts = self.vendor.map_or_else(ModelFacts::default, |vendor| {
            Catalog::builtin().facts(vendor, id)
        });
        let completion = self
            .config
            .completion_model(id, self.server.client(), facts);
        let Some(written) = written else {
            return completion
                .call(request.clone())
                .await
                .map_err(provider_error);
        };
        let mut stream = completion.stream(request.clone()).map_err(provider_error)?;
        while let Some(item) = stream.next().await {
            if let rig_core::streaming::Item::Event(rig_core::streaming::StreamEvent::Text {
                text,
                ..
            }) = item.map_err(provider_error)?
            {
                // Every text the server sent reaches the listener as it arrives,
                // untimed: nothing on this path may slow the model down.
                let _closed = written.send(text);
            }
        }
        stream.finish().await.map_err(provider_error)
    }

    pub(super) async fn embed(
        &self,
        id: &str,
        mut inputs: Vec<String>,
        query: bool,
        pinned: Option<usize>,
    ) -> Result<Vec<Vec<f64>>> {
        let prefix = match (query, self.local) {
            (true, Some(spec)) => spec.query_prefix,
            (false, Some(spec)) => spec.document_prefix,
            _ => "",
        };
        for input in &mut inputs {
            input.insert_str(0, prefix);
        }
        let client = self.server.client();
        let embedding = match &self.config {
            ProviderConfig::Gemini(config) => {
                config.clone().connect(client).embedding(id, pinned).erase()
            }
            ProviderConfig::OpenAi(config) => {
                config.clone().connect(client).embedding(id, pinned).erase()
            }
            ProviderConfig::Anthropic(_) => return Err(invalid(NOT_COMPATIBLE)),
        };
        let vectors = embedding.call(inputs).await.map_err(provider_error)?;
        Ok(vectors.embeddings.into_iter().map(|v| v.vec).collect())
    }

    pub(super) fn samples<'a>(
        &'a self,
        id: &'a str,
        settings: &'a Settings,
        text: &'a str,
        voice: &'a Voice,
    ) -> SampleStream<'a> {
        match &self.config {
            // Gemini answers a sentence whole, in a voice it names itself.
            ProviderConfig::Gemini(config) => {
                Box::pin(once(gemini_speech(config, &self.server, id, voice, text)))
            }
            ProviderConfig::OpenAi(_) => {
                let request = speaking::request(id, settings, voice, &self.speech.voice);
                wav::stream(speaking::say(&self.server, request, text))
            }
            ProviderConfig::Anthropic(_) => Box::pin(once(async { Err(invalid(NOT_COMPATIBLE)) })),
        }
    }

    pub(super) fn converses(&self) -> bool {
        self.speech.streamed
    }

    pub(super) fn converse<'a>(
        &'a self,
        id: &str,
        settings: &Settings,
        sentences: mpsc::UnboundedReceiver<String>,
        voice: &Voice,
    ) -> SampleStream<'a> {
        let request = speaking::request(id, settings, voice, &self.speech.voice);
        speaking::converse(&self.server, request, sentences)
    }

    pub(super) async fn transcribe(
        &self,
        id: &str,
        settings: &Settings,
        wav: Vec<u8>,
    ) -> Result<String> {
        let Some(spec) = self.local else {
            let client = self.server.client();
            let transcriber = match &self.config {
                ProviderConfig::Gemini(config) => {
                    config.clone().connect(client).transcription(id).erase()
                }
                ProviderConfig::OpenAi(config) => {
                    config.clone().connect(client).transcription(id).erase()
                }
                ProviderConfig::Anthropic(_) => return Err(invalid(NOT_COMPATIBLE)),
            };
            let mut request = rig_core::transcription::TranscriptionRequestBuilder::new(wav)
                .filename(Some("input.wav".into()));
            if let Some(language) = settings.language.as_deref() {
                request = request.language(language.to_owned());
            }
            let reply = transcriber
                .call(request.build())
                .await
                .map_err(provider_error)?;
            return Ok(reply.text);
        };
        hearing::hear(spec.engine, &self.server, id, settings, wav).await
    }

    pub(super) async fn models(&self) -> Result<Vec<String>> {
        if let Some(path) = self.key_check {
            let request = http::Request::get(format!("{}{path}", self.server.base()))
                .body(bytes::Bytes::new())?;
            tokio::time::timeout(KEY_TIMEOUT, self.server.send(request))
                .await
                .map_err(|_| status_error(None))??;
        }
        let client = self.server.client();
        let list = match &self.config {
            ProviderConfig::Gemini(config) => config.clone().connect(client).list_models().await,
            ProviderConfig::OpenAi(config) => config.clone().connect(client).list_models().await,
            ProviderConfig::Anthropic(config) => config.clone().connect(client).list_models().await,
        }
        .map_err(provider_error)?;
        Ok(list.data.into_iter().map(|model| model.id).collect())
    }
}

/// One sentence from Gemini, which answers it whole.
async fn gemini_speech(
    config: &GeminiConfig,
    server: &Server,
    id: &str,
    voice: &Voice,
    text: &str,
) -> Result<Pcm> {
    let provider = config.clone().connect(server.client());
    let request = AudioGenerationRequestBuilder::new(text, voice.speaker_or(GEMINI_VOICE)).build();
    let response = provider
        .audio_generation(id)
        .call(request)
        .await
        .map_err(provider_error)?;
    wav::decode_wav(&response.audio)
}

#[cfg(test)]
mod tests {
    use crate::testing::{answers, connection_to, models, provider, selection, serve};
    use anyhow::Result;
    use axum::{
        Router,
        http::{StatusCode, Uri},
    };
    use ene_rpc::{ModelProvider, model_selection::Role};
    use parking_lot::Mutex;
    use std::sync::Arc;

    /// A compatible server is asked over the completion API its settings name,
    /// and Sakura over its own.
    #[tokio::test]
    async fn a_model_is_asked_over_the_api_its_connection_names() -> Result<()> {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&asked);
        let router = Router::new().fallback(async move |uri: Uri| {
            record.lock().push(uri.path().to_owned());
            StatusCode::BAD_REQUEST
        });
        let (_serving, base) = serve(router).await?;
        let models = models().await?;
        for (adapter, settings, path) in [
            ("openai-compatible", &[][..], "/v1/chat/completions"),
            (
                "openai-compatible",
                &[("api", "responses")],
                "/v1/responses",
            ),
            ("sakura", &[], "/v1/chat/completions"),
        ] {
            let provider = ModelProvider {
                settings: answers(settings),
                ..provider(adapter, &format!("{base}/v1"))
            };
            let connection = connection_to("fixture", provider);
            let selection = selection(Role::Dialogue, &connection.id, "fixture");
            let model = models.model(selection, connection).await?;
            assert!(model.text("system", "hi").await.is_err());
            assert_eq!(asked.lock().last().map(String::as_str), Some(path));
        }
        Ok(())
    }
}
