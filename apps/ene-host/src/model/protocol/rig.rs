//! The servers Rig reaches: the providers it knows natively, and any server on
//! OpenAI's protocol - the host's own engines and the raw transcription
//! endpoints among them.
//!
//! A native provider and a compatible server are the same thing to Rig: one
//! configuration, one HTTP client, the facts its models are filed under. So one
//! type answers for both, and what is left of a provider's own differences is
//! one match per role - Gemini answers a sentence whole and names its own
//! voice, Anthropic serves language alone, Sakura fixes its own API.

use super::{
    Hearing, SampleStream, SpeechParams, await_gate, buffered, language_of, transcription_wav,
};
use crate::{
    error::{denied, invalid},
    model::{Model, adapters::AdapterKind, provider_error, text_setting},
    voice::Tuning,
    voice::voicevox::SynthGate,
};
use anyhow::{Context as _, Result, ensure};
use ene_rpc::{Connection, VoiceCatalog};
use futures_util::StreamExt as _;
use rig_core::{
    audio_generation::AudioGenerationRequestBuilder,
    catalog::{Catalog, ModelFacts},
    completion::{CompletionRequest, CompletionResponse},
    http_client::HttpClientExt as _,
    providers::{
        openai::{OpenAIConfig, Route},
        registry::{ProviderConfig, ProviderId},
    },
};
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Rig needs a key to build a request; the connection's HTTP client replaces
/// it with the real credential.
const PLACEHOLDER_KEY: &str = "placeholder";

/// How long checking an OpenRouter key may take.
const KEY_TIMEOUT: Duration = Duration::from_secs(10);

/// The voice Gemini speaks in when the character names none.
const GEMINI_VOICE: &str = "Kore";

pub(crate) struct Rig {
    config: ProviderConfig,
    /// The catalog entry a native provider's models are filed under; a server
    /// on OpenAI's protocol has none.
    provider: Option<ProviderId>,
    /// How this server hears a recording.
    hearing: Hearing,
    /// Whether its models are listed only for a key it accepts, as
    /// OpenRouter's are.
    keyed: bool,
}

impl Rig {
    /// A provider Rig speaks natively, on the connection's own endpoint.
    pub(crate) fn native(kind: AdapterKind, keyed: bool, base: &str) -> Result<Self> {
        let provider = kind
            .rig_vendor()
            .and_then(ProviderId::catalog)
            .ok_or_else(|| invalid("unknown provider adapter"))?;
        let config = provider
            .config(PLACEHOLDER_KEY)
            .ok_or_else(|| invalid("unknown provider adapter"))?
            .with_base_url(base);
        Ok(Self {
            config,
            provider: Some(provider),
            hearing: Hearing::OpenAi,
            keyed,
        })
    }

    /// The same type for a server on OpenAI's protocol: no catalog entry, and
    /// heard the way its own dialect says.
    fn openai(config: OpenAIConfig, hearing: Hearing) -> Self {
        Self {
            config: ProviderConfig::OpenAi(config),
            provider: None,
            hearing,
            keyed: false,
        }
    }

    /// A server on OpenAI's protocol, heard the way `hearing` says.
    pub(crate) fn compatible(
        connection: &Connection,
        base: &str,
        hearing: Hearing,
    ) -> Result<Self> {
        let config = OpenAIConfig::new(PLACEHOLDER_KEY)
            .with_base_url(base)
            .with_route(route(connection)?);
        Ok(Self::openai(config, hearing))
    }

    /// Sakura's own quirks: Chat Completions only, and an embedding reply that
    /// carries no usage and takes no width.
    pub(crate) fn sakura(base: &str) -> Self {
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
        Self::openai(
            OpenAIConfig::with_key(&dialect, PLACEHOLDER_KEY)
                .with_base_url(base)
                .with_route(Route::Chat),
            Hearing::OpenAi,
        )
    }

    /// The name a trace reports this server by.
    pub(super) fn name(&self) -> &'static str {
        match self.hearing {
            Hearing::Llama | Hearing::Whisper | Hearing::Speech => "local",
            _ if matches!(self.config, ProviderConfig::Gemini(_)) => "gemini",
            _ => "openai",
        }
    }

    /// One turn's reply, forwarding text deltas as they are written when a
    /// listener is listening.
    pub(super) async fn reply(
        &self,
        model: &Model,
        request: &CompletionRequest,
        progress: Option<&mpsc::Sender<Option<String>>>,
    ) -> Result<CompletionResponse> {
        let facts = self.provider.map_or_else(ModelFacts::default, |provider| {
            Catalog::builtin().facts(provider, &model.selection.model)
        });
        let completion =
            self.config
                .completion_model(&model.selection.model, model.http.clone(), facts);
        let Some(progress) = progress else {
            return completion
                .call(request.clone())
                .await
                .map_err(provider_error);
        };
        let mut stream = completion.stream(request.clone()).map_err(provider_error)?;
        let mut text = String::new();
        let mut last_flush = std::time::Instant::now();
        while let Some(item) = stream.next().await {
            if let rig_core::streaming::Item::Event(rig_core::streaming::StreamEvent::Text {
                text: delta,
                ..
            }) = item.map_err(provider_error)?
            {
                text.push_str(&delta);
                if crate::model::response::flush_due(&text, &delta, last_flush.elapsed()) {
                    let _closed = progress.send(Some(std::mem::take(&mut text))).await;
                    last_flush = std::time::Instant::now();
                }
            }
        }
        if !text.is_empty() {
            let _closed = progress.send(Some(text)).await;
        }
        stream.finish().await.map_err(provider_error)
    }

    /// Embeds `inputs`, worded the way this server's model expects a search
    /// query and a stored document.
    pub(super) async fn embed(
        &self,
        model: &Model,
        mut inputs: Vec<String>,
        query: bool,
        pinned: Option<usize>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>> {
        // A model the host runs itself was trained to expect its own wording
        // before a search query and before a stored document.
        let (query_prefix, document_prefix) = self.hearing.prefixes(&model.selection.model);
        let prefix = if query { query_prefix } else { document_prefix };
        if !prefix.is_empty() {
            for input in &mut inputs {
                input.insert_str(0, prefix);
            }
        }
        let embedding = match &self.config {
            ProviderConfig::Gemini(config) => config
                .clone()
                .connect(model.http.clone())
                .embedding(&model.selection.model, pinned)
                .erase(),
            ProviderConfig::OpenAi(config) => config
                .clone()
                .connect(model.http.clone())
                .embedding(&model.selection.model, pinned)
                .erase(),
            ProviderConfig::Anthropic(_) => {
                return Err(invalid("role requires an OpenAI-compatible provider"));
            }
        };
        let vectors = tokio::select! {
            () = cancel.cancelled() => anyhow::bail!("embedding cancelled"),
            reply = embedding.call(inputs) => reply.map_err(provider_error)?,
        };
        Ok(vectors
            .embeddings
            .into_iter()
            .map(|vector| vector.vec)
            .collect())
    }

    pub(super) fn samples<'a>(
        &'a self,
        model: &'a Model,
        text: &'a str,
        params: SpeechParams<'a>,
        gate: Option<SynthGate>,
        cancel: &'a CancellationToken,
    ) -> SampleStream<'a> {
        match &self.config {
            // Gemini answers a sentence whole, in a voice it names itself.
            ProviderConfig::Gemini(_) => buffered(
                gate,
                cancel,
                self.gemini_speech(model, params.voice, text, cancel),
            ),
            ProviderConfig::OpenAi(_) => speech_stream(model, text, params, gate, cancel),
            ProviderConfig::Anthropic(_) => Box::pin(futures_util::stream::once(async {
                Err(invalid("role requires an OpenAI-compatible provider"))
            })),
        }
    }

    pub(super) async fn transcribe(
        &self,
        model: &Model,
        pcm: &[u8],
        cancel: &CancellationToken,
    ) -> Result<String> {
        match self.hearing {
            Hearing::Raw => super::hearing::raw(model, pcm, cancel).await,
            Hearing::Llama => super::hearing::llama(model, pcm, cancel).await,
            Hearing::Whisper => super::hearing::whisper(model, pcm, cancel).await,
            Hearing::Speech => super::hearing::speech(model, pcm, cancel).await,
            Hearing::OpenAi => {
                let transcriber = match &self.config {
                    ProviderConfig::Gemini(config) => config
                        .clone()
                        .connect(model.http.clone())
                        .transcription(&model.selection.model)
                        .erase(),
                    ProviderConfig::OpenAi(config) => config
                        .clone()
                        .connect(model.http.clone())
                        .transcription(&model.selection.model)
                        .erase(),
                    ProviderConfig::Anthropic(_) => {
                        return Err(invalid("role requires an OpenAI-compatible provider"));
                    }
                };
                let wav = transcription_wav(pcm)?;
                let mut request = rig_core::transcription::TranscriptionRequestBuilder::new(wav)
                    .filename(Some("input.wav".into()));
                if let Some(language) = language_of(model) {
                    request = request.language(language);
                }
                let reply = tokio::select! {
                    () = cancel.cancelled() => return Err(denied("transcription cancelled")),
                    reply = transcriber.call(request.build()) => reply.map_err(provider_error)?,
                };
                Ok(reply.text)
            }
        }
    }

    /// The speakers this server offers: Gemini names its own and keeps its own
    /// pace, so only a name it is given reaches it, and any other server takes
    /// the speaker's name as it is typed, at a speed it reads.
    pub(super) fn voices(&self) -> VoiceCatalog {
        match &self.config {
            ProviderConfig::Gemini(_) => VoiceCatalog {
                custom_voice: true,
                ..Default::default()
            },
            _ => VoiceCatalog {
                custom_voice: true,
                speed: true,
                settings: vec![text_setting("instructions", "話し方の指示", "")],
                ..Default::default()
            },
        }
    }

    /// The models this server lists. OpenRouter lists them only for a key it
    /// accepts, so the key is checked before the list is asked for.
    pub(super) async fn models(&self, model: &Model) -> Result<Vec<String>> {
        if self.keyed {
            let request = http::Request::get(format!("{}/key", model.endpoint));
            let answer = tokio::time::timeout(
                KEY_TIMEOUT,
                model.http.send(request.body(bytes::Bytes::new())?),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(crate::error::status_error(None))?;
            if !answer.status().is_success() {
                return Err(crate::error::status_error(Some(answer.status())).into());
            }
        }
        let http = model.http.clone();
        let list = match self.config.clone() {
            ProviderConfig::OpenAi(config) => config.connect(http).list_models().await,
            ProviderConfig::Anthropic(config) => config.connect(http).list_models().await,
            ProviderConfig::Gemini(config) => config.connect(http).list_models().await,
        }
        .map_err(provider_error)?;
        Ok(list.data.into_iter().map(|model| model.id).collect())
    }

    /// Gemini's buffered speech, decoded off the async runtime.
    async fn gemini_speech(
        &self,
        model: &Model,
        voice: &str,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<(Vec<u8>, u32)> {
        let ProviderConfig::Gemini(config) = &self.config else {
            return Err(invalid("role requires a Gemini provider"));
        };
        let provider = config.clone().connect(model.http.clone());
        let voice = if voice.trim().is_empty() {
            GEMINI_VOICE
        } else {
            voice.trim()
        };
        let request = AudioGenerationRequestBuilder::new(text, voice).build();
        let generation = provider
            .audio_generation(&model.selection.model)
            .call(request);
        let response = tokio::select! {
            () = cancel.cancelled() => return Err(denied("speech cancelled")),
            result = generation => result.map_err(provider_error)?,
        };
        // A long clip would otherwise stall every other speech and
        // transcription task on the worker.
        tokio::task::spawn_blocking(move || crate::voice::wav::decode_wav(&response.audio))
            .await
            .context("audio decoding task failed")?
    }
}

/// The route a compatible server's completion takes, named in its options as
/// `"api"`: Chat Completions, the one every such server serves, when it names
/// none.
pub(crate) fn route(connection: &Connection) -> Result<Route> {
    let options = connection.options_json.trim();
    if AdapterKind::parse(&connection.adapter) != Some(AdapterKind::Compatible)
        || options.is_empty()
    {
        return Ok(Route::Chat);
    }
    let options: serde_json::Value = serde_json::from_str(options)
        .map_err(|_| crate::error::reject(ene_rpc::ErrorReason::OptionsNotObject))?;
    match options.get("api") {
        None => Ok(Route::Chat),
        Some(serde_json::Value::String(api)) if api == "chat" => Ok(Route::Chat),
        Some(serde_json::Value::String(api)) if api == "responses" => Ok(Route::Responses),
        Some(_) => Err(invalid(
            r#"provider option "api" must be "chat" or "responses""#,
        )),
    }
}

/// One sentence of speech, streamed as the server produces it.
///
/// A server that answers a WAV is read past its header and streamed as the
/// samples that follow it; a server that answers raw PCM is streamed as it is.
fn speech_stream<'a>(
    model: &'a Model,
    text: &'a str,
    params: SpeechParams<'a>,
    gate: Option<SynthGate>,
    cancel: &'a CancellationToken,
) -> SampleStream<'a> {
    Box::pin(async_stream::try_stream! {
        await_gate(gate, cancel).await?;
        let request = speech_request(model, text, params.voice, params.tuning)?;
        let response = speech_response(model, request, cancel).await?;
        let mut body = response.into_body();
        let mut buffer: Vec<u8> = Vec::new();
        let mut rate = None;
        let mut total = 0;
        while let Some(chunk) = next_chunk(&mut body, cancel).await? {
            buffer.extend_from_slice(&chunk);
            if rate.is_none() {
                match framing(&buffer)? {
                    // The first bytes are still arriving.
                    Framing::Undecided => continue,
                    Framing::Pcm => rate = Some(crate::voice::WIRE_RATE),
                    Framing::Wav(header) => {
                        buffer.drain(..header.data_offset);
                        rate = Some(header.sample_rate);
                    }
                }
            }
            let Some(sample_rate) = rate else { continue };
            // A trailing odd byte stays behind for the chunk it belongs to, so
            // a 16-bit sample is never split across two pieces.
            let pcm = crate::voice::wav::take_aligned(&mut buffer);
            if pcm.is_empty() {
                continue;
            }
            total += pcm.len();
            // The stream macro cannot rewrite a check inside a nested macro,
            // so the budget is a plain comparison here.
            if total > crate::voice::MAX_AUDIO {
                Err(anyhow::anyhow!("speech exceeds audio budget"))?;
            }
            yield (pcm, sample_rate);
        }
        // An answer shorter than the tag that decides its framing is PCM too.
        if rate.is_none() && !buffer.starts_with(b"RIFF") {
            rate = Some(crate::voice::WIRE_RATE);
        }
        if let Some(sample_rate) = rate {
            let pcm = crate::voice::wav::take_aligned(&mut buffer);
            if !pcm.is_empty() {
                total += pcm.len();
                if total > crate::voice::MAX_AUDIO {
                    Err(anyhow::anyhow!("speech exceeds audio budget"))?;
                }
                yield (pcm, sample_rate);
            }
        }
        if !buffer.is_empty() {
            Err(anyhow::anyhow!(
                "the speech server's audio ended inside a sample"
            ))?;
        }
        if rate.is_none() {
            Err(anyhow::anyhow!("the speech server returned no audio"))?;
        }
    })
}

/// The fields a model's `extra_body` may not replace.
/// The guide keys are ene's own and never reach the engine either.
const RESERVED: [&str; 6] = [
    "model",
    "input",
    "voice",
    "response_format",
    "speech_guide",
    "speech_markup",
];

/// The `/audio/speech` request one sentence becomes.
fn speech_request(
    model: &Model,
    text: &str,
    voice: &str,
    tuning: &Tuning,
) -> Result<http::Request<bytes::Bytes>> {
    let voice = if voice.trim().is_empty() {
        "alloy"
    } else {
        voice.trim()
    };
    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(model.selection.model));
    body.insert("input".into(), json!(text));
    body.insert("voice".into(), json!(voice));
    body.insert("response_format".into(), json!("pcm"));
    body.insert("speed".into(), json!(tuning.speed));
    // An engine's own switches, such as OpenAI's `instructions` or
    // Irodori-TTS's `num_steps`, ride along as they are, from the model and
    // then from the voice, unless they would redefine the request.
    for (key, value) in model.params.extra_body.iter().chain(&tuning.params) {
        if !RESERVED.contains(&key.as_str()) {
            body.insert(key.clone(), value.clone());
        }
    }
    let url = format!("{}/audio/speech", model.endpoint.trim_end_matches('/'));
    let body = serde_json::to_vec(&serde_json::Value::Object(body))?;
    Ok(http::Request::post(url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(bytes::Bytes::from(body))?)
}

/// Posts the request and holds the answer's own body, which streams.
async fn speech_response(
    model: &Model,
    request: http::Request<bytes::Bytes>,
    cancel: &CancellationToken,
) -> Result<rig_core::http_client::StreamingResponse> {
    let answer = tokio::select! {
        () = cancel.cancelled() => Err(denied("speech cancelled"))?,
        answer = model.http.send_streaming(request) => answer,
    };
    // The transport's own message can quote the request, which carries the
    // character's words, so only the failure itself reaches the log.
    let response = answer.map_err(|_| anyhow::anyhow!("the speech server is unreachable"))?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "the speech server refused the request: {status}"
    );
    Ok(response)
}

/// Waits for the next piece of the answer, unless the turn is cancelled first.
async fn next_chunk(
    chunks: &mut rig_core::http_client::BoxedStream,
    cancel: &CancellationToken,
) -> Result<Option<bytes::Bytes>> {
    tokio::select! {
        () = cancel.cancelled() => Err(denied("speech cancelled")),
        chunk = chunks.next() => match chunk {
            Some(chunk) => Ok(Some(chunk.map_err(|_| {
                anyhow::anyhow!("the speech server's audio stopped early")
            })?)),
            None => Ok(None),
        },
    }
}

/// How the first bytes of a streamed answer are framed.
enum Framing {
    /// Not enough bytes have arrived to tell yet.
    Undecided,
    /// Raw 16-bit PCM at the wire rate.
    Pcm,
    /// A WAV, with the header the caller skips.
    Wav(crate::voice::wav::WavHeader),
}

/// Reads the framing of `buffer`, which only ever grows.
fn framing(buffer: &[u8]) -> Result<Framing> {
    // The shortest tag that decides between a WAV and raw samples.
    const TAG: usize = 4;
    if buffer.len() < TAG {
        return Ok(if b"RIFF".starts_with(buffer) {
            Framing::Undecided
        } else {
            Framing::Pcm
        });
    }
    if !buffer.starts_with(b"RIFF") {
        return Ok(Framing::Pcm);
    }
    Ok(match crate::voice::wav::parse_wav_header(buffer)? {
        Some(header) => Framing::Wav(header),
        None => Framing::Undecided,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, body::Body, extract::State, response::IntoResponse, routing::post};
    use bytes::Bytes;
    use ene_rpc::Connection;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    /// The rate every speech answer is normalized to.
    const RATE: u32 = crate::voice::WIRE_RATE;

    /// A connection naming `adapter`, at `endpoint`, with `options`.
    fn connection(adapter: &str, endpoint: &str, options: &str) -> Connection {
        Connection {
            id: "fixture".into(),
            revision: 1,
            adapter: adapter.into(),
            endpoint: endpoint.into(),
            options_json: options.into(),
            kind: ene_rpc::ProviderKind::Model.into(),
            enabled: true,
            ..Default::default()
        }
    }

    /// The synthesis model one fixture server speaks through.
    async fn model(state: &std::path::Path, endpoint: &str, params: &str) -> Result<Model> {
        let db = crate::store::open(state).await?;
        let models = crate::model::Models::new(db, state.to_owned())?;
        let connection = connection("openai-compatible", endpoint, "");
        let selection = ene_rpc::ModelSelection {
            role: ene_rpc::model_selection::Role::Synthesis.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
            params_json: params.into(),
            ..Default::default()
        };
        models.model(selection, connection).await
    }

    /// Serves `router` on a loopback port and answers its base URL.
    async fn serve(
        router: Router,
    ) -> Result<(
        String,
        tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
    )> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let served = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, router).await
        }));
        Ok((endpoint, served))
    }

    /// What one request of the fixture speaker was asked with.
    #[derive(Default)]
    struct Recorded {
        requests: AtomicUsize,
        bodies: parking_lot::Mutex<Vec<Value>>,
    }

    /// A speech server that only sends its last piece once the first arrived.
    #[derive(Default)]
    struct Gate {
        released: Notify,
        hits: AtomicUsize,
        sent: AtomicUsize,
    }

    async fn gated_speech(State(gate): State<Arc<Gate>>) -> impl IntoResponse {
        gate.hits.fetch_add(1, Ordering::Relaxed);
        let first = gate.clone();
        let stream = async_stream::stream! {
            first.sent.fetch_add(1, Ordering::Relaxed);
            yield Ok::<_, std::io::Error>(Bytes::from_static(&[1, 0, 2]));
            gate.released.notified().await;
            first.sent.fetch_add(1, Ordering::Relaxed);
            yield Ok(Bytes::from_static(&[0, 3, 0]));
        };
        Body::from_stream(stream)
    }

    async fn recorded_speech(
        State(recorded): State<Arc<Recorded>>,
        Json(request): Json<Value>,
    ) -> impl IntoResponse {
        recorded.requests.fetch_add(1, Ordering::Relaxed);
        recorded.bodies.lock().push(request);
        (
            [("content-type", "application/octet-stream")],
            vec![1_u8, 0],
        )
    }

    /// The API a compatible connection names, and the one every other adapter
    /// fixes for itself.
    #[test]
    fn a_compatible_server_names_its_api_and_the_others_fix_their_own() {
        let local = "http://127.0.0.1:18765/v1";
        for (options, route_wanted) in [
            ("", Route::Chat),
            (r#"{"api":"chat"}"#, Route::Chat),
            (r#"{"api":"responses"}"#, Route::Responses),
        ] {
            let connection = connection("openai-compatible", local, options);
            assert_eq!(route(&connection).unwrap_or(Route::Chat), route_wanted);
        }
        let unknown = connection("openai-compatible", local, r#"{"api":"soap"}"#);
        assert!(route(&unknown).is_err());
        // Sakura fixes its own API, whatever the options say.
        let sakura = connection(
            "sakura",
            "https://api.ai.sakura.ad.jp/v1",
            r#"{"api":"responses"}"#,
        );
        assert_eq!(route(&sakura).unwrap_or(Route::Chat), Route::Chat);
    }

    #[test]
    fn a_framing_waits_for_the_bytes_that_decide_it() {
        let wav = crate::voice::wav::encode_wav(16_000, &[1, 0, 2, 0]).expect("wav");
        assert!(matches!(
            framing(b"RIF").unwrap_or(Framing::Pcm),
            Framing::Undecided
        ));
        assert!(matches!(
            framing(&wav[..20]).unwrap_or(Framing::Pcm),
            Framing::Undecided
        ));
        assert!(matches!(
            framing(&wav).unwrap_or(Framing::Pcm),
            Framing::Wav(crate::voice::wav::WavHeader {
                sample_rate: 16_000,
                data_offset: 44
            })
        ));
        // Anything else is raw PCM at the wire rate.
        assert!(matches!(
            framing(&[1, 0, 2, 0]).unwrap_or(Framing::Pcm),
            Framing::Pcm
        ));
    }

    #[test]
    fn an_odd_trailing_byte_waits_for_the_rest_of_its_sample() {
        let mut buffer = vec![1, 0, 2];
        assert_eq!(crate::voice::wav::take_aligned(&mut buffer), vec![1, 0]);
        assert_eq!(buffer, vec![2]);
        buffer.push(0);
        assert_eq!(crate::voice::wav::take_aligned(&mut buffer), vec![2, 0]);
        assert_eq!(buffer, [] as [u8; 0]);
    }

    #[tokio::test]
    async fn a_streamed_answer_arrives_before_the_server_has_finished_it() -> Result<()> {
        let gate = Arc::new(Gate::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(gated_speech))
            .with_state(Arc::clone(&gate));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let engine = model(root.path(), &format!("{endpoint}/v1"), "").await?;
        let cancel = CancellationToken::new();
        let tuning = crate::voice::Tuning::default();
        let mut parts = Box::pin(engine.protocol.samples(
            &engine,
            "The speaker fixture is long enough",
            SpeechParams {
                voice: "fixture-voice",
                tuning: &tuning,
                hints: crate::voice::voicevox::SynthHints::default(),
            },
            None,
            &cancel,
        ));
        // The first piece is what the server had already sent: two samples,
        // while the odd byte of the third waits for the rest of its sample.
        let first = tokio::time::timeout(Duration::from_millis(800), parts.next())
            .await?
            .context("the stream ended early")??;
        assert_eq!(first, (vec![1, 0], RATE));
        // The fixture sends the rest only because that first piece arrived.
        gate.released.notify_one();
        let second = tokio::time::timeout(Duration::from_secs(5), parts.next())
            .await?
            .context("the stream ended early")??;
        assert_eq!(second, (vec![2, 0, 3, 0], RATE));
        let rest = tokio::time::timeout(Duration::from_secs(5), parts.next())
            .await
            .context("the stream did not end")?;
        assert!(rest.is_none(), "{rest:?}");
        Ok(())
    }

    #[tokio::test]
    async fn an_engines_own_switches_ride_along_without_redefining_the_request() -> Result<()> {
        let recorded = Arc::new(Recorded::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(recorded_speech))
            .with_state(Arc::clone(&recorded));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let options = json!({
            "extra_body": {
                "num_steps": 10,
                "cfg_scale": 1.5,
                "model": "wrong",
                "input": "wrong",
                "voice": "wrong",
                "response_format": "wav",
                "irodori": {"mode": "fast"},
            },
        });
        let engine = model(root.path(), &format!("{endpoint}/v1"), &options.to_string()).await?;
        let tuning = crate::voice::Tuning {
            speed: 1.25,
            params: serde_json::from_value(json!({"instructions": "gentle", "num_steps": 12}))?,
        };
        let answer = sentence(&engine, "The style fixture is long enough", &tuning).await?;
        assert_eq!(answer, vec![1, 0]);
        let body = recorded.bodies.lock().remove(0);
        // The reserved fields are the request's own.
        assert_eq!(body["model"], "fixture");
        assert_eq!(body["input"], "The style fixture is long enough");
        assert_eq!(body["voice"], "fixture-voice");
        assert_eq!(body["response_format"], "pcm");
        assert_eq!(body["speed"], 1.25);
        // The voice's own settings ride along, over the model's.
        assert_eq!(body["instructions"], "gentle");
        assert_eq!(body["irodori"]["mode"], "fast");
        assert_eq!(body["num_steps"], 12);
        assert_eq!(body["cfg_scale"], 1.5);
        // A voice without instructions asks for none at all.
        sentence(
            &engine,
            "The plain fixture is long enough",
            &crate::voice::Tuning::default(),
        )
        .await?;
        let body = recorded.bodies.lock().remove(0);
        assert!(body.get("instructions").is_none(), "{body}");
        Ok(())
    }

    /// One sentence's samples, read as the whole clip they make up.
    async fn sentence(model: &Model, text: &str, tuning: &crate::voice::Tuning) -> Result<Vec<u8>> {
        let cancel = CancellationToken::new();
        let mut parts = Box::pin(model.protocol.samples(
            model,
            text,
            SpeechParams {
                voice: "fixture-voice",
                tuning,
                hints: crate::voice::voicevox::SynthHints::default(),
            },
            None,
            &cancel,
        ));
        let mut pcm = Vec::new();
        while let Some(part) = parts.next().await {
            pcm.extend(part?.0);
        }
        Ok(pcm)
    }
}
