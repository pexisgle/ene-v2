//! Speaks through a VOICEVOX-compatible engine: the host's own local one, or
//! any other the operator points a connection at.
//!
//! A spoken answer waits for this engine, so everything here keeps that wait
//! short: a style is loaded before the first sentence needs it, and the
//! samples of a long sentence arrive as the engine produces them.
use anyhow::{Context as _, Result, ensure};
use futures_util::{Stream, StreamExt as _};
use parking_lot::Mutex;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// How long loading one style may take.
const WARM_TIMEOUT: Duration = Duration::from_secs(2);
/// The audio the engine streams in one piece of a long sentence, in seconds.
///
/// Each piece costs the engine a fixed overhead, so short pieces trade speed
/// for the first sound. The CPU engine 0.26 on a laptop streamed 9 s of speech
/// at 1.23 times real time in 0.3 s pieces, which starved playback all through
/// the sentence; 1 s pieces ran at 0.72 times real time and spoke within 0.9 s.
const SEGMENT_LENGTH: &str = "1";
/// The silence the engine leaves before a first chunk, and after one that is
/// not the last: enough to keep the phonemes from clipping, no more.
const PRE_PHONEME_LENGTH: f64 = 0.01;
const POST_PHONEME_LENGTH: f64 = 0.03;

#[derive(Clone)]
pub(crate) struct Engine {
    http: reqwest::Client,
    /// The styles each engine has already loaded.
    initialized_speakers: Arc<Mutex<HashSet<(String, u64)>>>,
}

/// Where one chunk of a sentence sits in it, which decides how much silence the
/// engine leaves around the chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SynthHints {
    pub(crate) first_chunk: bool,
    pub(crate) final_chunk: bool,
}

/// A future a caller holds the synthesis request with, once the engine has
/// answered its audio query. The gate lets the query start while something
/// else, such as the audio of the previous chunk, is still playing.
pub(crate) type SynthGate = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

impl Engine {
    pub(crate) fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            initialized_speakers: Arc::default(),
        }
    }

    /// Loads a style in the engine before the first sentence needs it, so the
    /// engine's own initialisation does not delay the voice.
    pub(crate) async fn warm_speaker(
        &self,
        model: &crate::model::Model,
        voice: &str,
    ) -> Result<()> {
        let speaker = speaker_of(model, voice)?;
        let key = (model.endpoint.clone(), speaker);
        if self.initialized_speakers.lock().contains(&key) {
            return Ok(());
        }
        let url = format!(
            "{}/initialize_speaker?speaker={speaker}&skip_reinit=true",
            model.endpoint
        );
        let answer = self.http.post(url).timeout(WARM_TIMEOUT).send().await;
        ensure!(
            answer.is_ok_and(|answer| answer.status().is_success()),
            "the speech engine could not load that style"
        );
        self.initialized_speakers.lock().insert(key);
        Ok(())
    }
}

/// Sends one request through the connection's client and reads the whole body.
async fn exchange(
    model: &crate::model::Model,
    request: http::Request<bytes::Bytes>,
) -> Result<Vec<u8>> {
    use rig_core::http_client::HttpClientExt as _;
    let response = model
        .http
        .send_streaming(request)
        .await
        .map_err(|_| anyhow::anyhow!("the speech engine is unreachable"))?;
    ensure!(
        response.status().is_success(),
        "the speech engine refused the request: {}",
        response.status()
    );
    crate::model::read_stream(response, super::synthesis::MAX_AUDIO).await
}

/// The engine's speaker styles, grouped by speaker.
pub(crate) async fn voices(model: &crate::model::Model) -> Result<Vec<ene_rpc::VoiceInfo>> {
    #[derive(serde::Deserialize)]
    struct Speaker {
        name: String,
        styles: Vec<Style>,
    }
    #[derive(serde::Deserialize)]
    struct Style {
        id: u64,
        name: String,
    }
    let request =
        http::Request::get(format!("{}/speakers", model.endpoint)).body(bytes::Bytes::new())?;
    let speakers: Vec<Speaker> = serde_json::from_slice(&exchange(model, request).await?)?;
    Ok(speakers
        .into_iter()
        .flat_map(|speaker| {
            speaker
                .styles
                .into_iter()
                .map(move |style| ene_rpc::VoiceInfo {
                    id: style.id.to_string(),
                    label: style.name,
                    group: speaker.name.clone(),
                    ..Default::default()
                })
        })
        .collect())
}

/// The style number `voice`, or else the model, names.
fn speaker_of(model: &crate::model::Model, voice: &str) -> Result<u64> {
    let id = |text: &str| text.split(':').next().unwrap_or("").trim().to_owned();
    match id(voice).as_str() {
        // The host's own engine is chosen by name, so a model that names no
        // style speaks in the first one.
        "" => Ok(id(&model.selection.model).parse().unwrap_or(3)),
        style => style.parse().context("invalid VOICEVOX style"),
    }
}

/// One sentence as 16-bit mono PCM and its rate. The voice, or else the
/// model, names the style by its leading number.
pub(crate) async fn synthesize(
    model: &crate::model::Model,
    text: &str,
    voice: &str,
    tuning: &super::Tuning,
) -> Result<(Vec<u8>, u32)> {
    let cancel = CancellationToken::new();
    let stream = synthesize_stream(model, text, voice, tuning, SynthHints::default(), &cancel);
    tokio::pin!(stream);
    let mut audio = Vec::new();
    let mut rate = 0;
    while let Some(part) = stream.next().await {
        let (pcm, source_rate) = part?;
        ensure!(
            audio.len() + pcm.len() <= super::synthesis::MAX_AUDIO,
            "speech exceeds audio budget"
        );
        rate = source_rate;
        audio.extend(pcm);
    }
    ensure!(rate != 0, "the speech engine returned no audio");
    Ok((audio, rate))
}

/// One sentence as 16-bit mono PCM and its rate, in the pieces the engine
/// produces them in.
pub(crate) fn synthesize_stream<'a>(
    model: &'a crate::model::Model,
    text: &'a str,
    voice: &'a str,
    tuning: &'a super::Tuning,
    hints: SynthHints,
    cancel: &'a CancellationToken,
) -> impl Stream<Item = Result<(Vec<u8>, u32)>> + 'a {
    synthesize_stream_gated(model, text, voice, tuning, hints, None, cancel)
}

/// The same sentence, held behind `gate` once the engine has answered its audio
/// query, so a caller can let the query run immediately and start the
/// synthesis itself later.
#[expect(
    clippy::too_many_arguments,
    reason = "a sentence and its hints, plus the gate a held caller adds"
)]
pub(crate) fn synthesize_stream_gated<'a>(
    model: &'a crate::model::Model,
    text: &'a str,
    voice: &'a str,
    tuning: &'a super::Tuning,
    hints: SynthHints,
    gate: Option<SynthGate>,
    cancel: &'a CancellationToken,
) -> impl Stream<Item = Result<(Vec<u8>, u32)>> + 'a {
    async_stream::try_stream! {
        let speaker = speaker_of(model, voice)?;
        let query = audio_query(model, speaker, text, tuning, hints, cancel).await?;
        if let Some(gate) = gate {
            await_gate(gate, cancel).await?;
        }
        let body = bytes::Bytes::from(serde_json::to_vec(&query)?);
        let answer = synthesis_response(model, speaker, &body, cancel).await?;
        let mut chunks = answer.into_body();
        let mut buffer: Vec<u8> = Vec::new();
        let mut rate = None;
        while let Some(chunk) = next_chunk(&mut chunks, cancel).await? {
            buffer.extend_from_slice(&chunk);
            if rate.is_none() {
                match super::wav::parse_wav_header(&buffer)? {
                    Some(header) => {
                        buffer = buffer.split_off(header.data_offset);
                        rate = Some(header.sample_rate);
                    }
                    // The rest of the header is still arriving.
                    None => continue,
                }
            }
            let Some(sample_rate) = rate else { continue };
            let pcm = take_aligned(&mut buffer);
            if !pcm.is_empty() {
                yield (pcm, sample_rate);
            }
        }
        if !buffer.is_empty() {
            Err(anyhow::anyhow!(
                "the speech engine's audio ended inside a sample"
            ))?;
        }
        if rate.is_none() {
            Err(anyhow::anyhow!("the speech engine returned no audio"))?;
        }
    }
}

/// The engine's answer to one synthesis request, streamed.
///
/// A newer engine streams the sentence as it synthesizes it; one that does not
/// serve that route is asked for the whole sentence instead, which is the only
/// difference the caller sees.
async fn synthesis_response(
    model: &crate::model::Model,
    speaker: u64,
    body: &bytes::Bytes,
    cancel: &CancellationToken,
) -> Result<rig_core::http_client::StreamingResponse> {
    if !streaming_unsupported()
        .lock()
        .contains_key(model.endpoint.as_str())
    {
        let url = format!(
            "{}/streaming_synthesis?speaker={speaker}&segment_length={SEGMENT_LENGTH}",
            model.endpoint
        );
        if let Some(answer) = post_stream(model, url, body.clone(), cancel).await? {
            return Ok(answer);
        }
        // An older engine answers `404` here, so the route costs one request
        // once per endpoint and never again.
        streaming_unsupported()
            .lock()
            .insert(model.endpoint.clone(), false);
    }
    let url = format!("{}/synthesis?speaker={speaker}", model.endpoint);
    post_stream(model, url, body.clone(), cancel)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the speech engine does not serve synthesis"))
}

/// The endpoints known not to serve `/streaming_synthesis`.
fn streaming_unsupported() -> &'static Mutex<HashMap<String, bool>> {
    static KNOWN: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    KNOWN.get_or_init(Mutex::default)
}

/// Posts `body` and returns the answer's own byte stream, or `None` when the
/// engine does not serve that route at all.
async fn post_stream(
    model: &crate::model::Model,
    url: String,
    body: bytes::Bytes,
    cancel: &CancellationToken,
) -> Result<Option<rig_core::http_client::StreamingResponse>> {
    use rig_core::http_client::HttpClientExt as _;
    let request = http::Request::post(url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)?;
    let answer = tokio::select! {
        () = cancel.cancelled() => Err(crate::error::denied("speech cancelled"))?,
        answer = model.http.send_streaming(request) => answer,
    };
    let response = match answer {
        Ok(response) => response,
        // An older engine answers the route it does not serve with `404`, and
        // the transport reports that as a failure rather than a reply.
        Err(error) if missing_route(&error) => return Ok(None),
        Err(_error) => return Err(anyhow::anyhow!("the speech engine is unreachable")),
    };
    let status = response.status();
    ensure!(
        status.is_success(),
        "the speech engine refused the request: {status}"
    );
    Ok(Some(response))
}

/// Whether `error` is an engine saying it does not serve the route at all.
fn missing_route(error: &rig_core::http_client::Error) -> bool {
    error
        .non_success_status()
        .is_some_and(|status| matches!(status.as_u16(), 404 | 405 | 501))
}

/// The voice settings VOICEVOX reads: the key in `params`, the audio query's
/// field and the range the engine accepts.
const PARAMS: [(&str, &str, std::ops::RangeInclusive<f32>); 3] = [
    ("pitch", "pitchScale", -0.15..=0.15),
    ("intonation", "intonationScale", 0.0..=2.0),
    ("volume", "volumeScale", 0.0..=2.0),
];

/// The settings `PARAMS` reads, as the settings page shows them.
pub(crate) fn settings() -> Vec<ene_rpc::SettingField> {
    [
        ("pitch", "音高（-0.15〜0.15）", "0"),
        ("intonation", "抑揚（0〜2）", "1"),
        ("volume", "音量（0〜2）", "1"),
    ]
    .into_iter()
    .map(|(key, label, default)| ene_rpc::SettingField {
        key: key.into(),
        label: label.into(),
        r#type: ene_rpc::setting_field::Type::Number.into(),
        default_value: default.into(),
        ..Default::default()
    })
    .collect()
}

/// The engine's own audio query, with the character's tuning and the silence a
/// chunk of an utterance needs.
async fn audio_query(
    model: &crate::model::Model,
    speaker: u64,
    text: &str,
    tuning: &super::Tuning,
    hints: SynthHints,
    cancel: &CancellationToken,
) -> Result<serde_json::Value> {
    let query = form_urlencoded_query(speaker, text);
    let request = http::Request::post(format!("{}/audio_query?{query}", model.endpoint))
        .body(bytes::Bytes::new())?;
    let body = tokio::select! {
        () = cancel.cancelled() => Err(crate::error::denied("speech cancelled"))?,
        body = exchange(model, request) => body?,
    };
    let mut query: serde_json::Value = serde_json::from_slice(&body)?;
    let fields = query
        .as_object_mut()
        .context("invalid VOICEVOX audio query")?;
    fields.insert("speedScale".into(), tuning.speed.into());
    fields.insert("outputStereo".into(), false.into());
    for (key, field, range) in PARAMS {
        if let Some(value) = tuning.number(key, range) {
            fields.insert(field.into(), value.into());
        }
    }
    // The engine pads every chunk with silence; only the first and the last of
    // an utterance need it, and each one costs the listener a pause.
    if hints.first_chunk {
        fields.insert("prePhonemeLength".into(), PRE_PHONEME_LENGTH.into());
    }
    if !hints.final_chunk {
        fields.insert("postPhonemeLength".into(), POST_PHONEME_LENGTH.into());
    }
    Ok(query)
}

/// Waits for the caller's gate to open, unless the turn is cancelled first.
async fn await_gate(gate: SynthGate, cancel: &CancellationToken) -> Result<()> {
    tokio::select! {
        () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
        () = gate => Ok(()),
    }
}

/// Waits for the next piece of the answer, unless the turn is cancelled first.
async fn next_chunk(
    chunks: &mut rig_core::http_client::BoxedStream,
    cancel: &CancellationToken,
) -> Result<Option<bytes::Bytes>> {
    tokio::select! {
        () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
        chunk = chunks.next() => match chunk {
            Some(chunk) => Ok(Some(chunk.map_err(|_| {
                anyhow::anyhow!("the speech engine's audio stopped early")
            })?)),
            None => Ok(None),
        },
    }
}

/// Takes the whole samples out of `buffer`, leaving a trailing odd byte for the
/// chunk it belongs to.
fn take_aligned(buffer: &mut Vec<u8>) -> Vec<u8> {
    let aligned = buffer.len() & !1;
    let tail = buffer.split_off(aligned);
    std::mem::replace(buffer, tail)
}

fn form_urlencoded_query(speaker: u64, text: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("speaker", &speaker.to_string())
        .append_pair("text", text)
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, body::Body, extract::State, response::IntoResponse};
    use bytes::Bytes;
    use http::StatusCode;
    use serde_json::{Value, json};

    /// What a fixture engine was asked to do.
    #[derive(Default)]
    struct Calls {
        streaming: usize,
        synthesis: usize,
        initialized: Vec<String>,
        bodies: Vec<Value>,
    }

    struct Fixture {
        endpoint: String,
        calls: Arc<Mutex<Calls>>,
        task: tokio::task::JoinHandle<()>,
    }

    /// The PCM a fixture speaks, and the WAV it answers with.
    fn pcm() -> Vec<u8> {
        (0..64u8).collect()
    }

    fn wav() -> Vec<u8> {
        super::super::wav::encode_wav(24_000, &pcm()).expect("wav")
    }

    async fn audio_query() -> Json<Value> {
        Json(json!({
            "speedScale": 1.0,
            "pitchScale": 0.0,
            "intonationScale": 1.0,
            "prePhonemeLength": 0.1,
            "postPhonemeLength": 0.1,
            "outputStereo": false,
        }))
    }

    /// An engine that takes seconds to plan a sentence, so a cancelled turn has
    /// to stop waiting for it.
    async fn slow_audio_query() -> Json<Value> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        audio_query().await
    }

    fn record(calls: &Arc<Mutex<Calls>>, body: &Bytes) {
        let mut calls = calls.lock();
        calls.bodies.push(
            serde_json::from_slice(body).unwrap_or_else(|_| Value::Object(Default::default())),
        );
    }

    /// Answers with the whole sentence at once, as an engine without
    /// `/streaming_synthesis` does.
    async fn synthesis(State(calls): State<Arc<Mutex<Calls>>>, body: Bytes) -> impl IntoResponse {
        calls.lock().synthesis += 1;
        record(&calls, &body);
        wav()
    }

    /// Answers with the sentence in several pieces, each a separate HTTP chunk.
    async fn streaming(State(calls): State<Arc<Mutex<Calls>>>, body: Bytes) -> impl IntoResponse {
        calls.lock().streaming += 1;
        record(&calls, &body);
        let wav = wav();
        let parts = [
            wav[..20].to_vec(),
            wav[20..44].to_vec(),
            wav[44..46].to_vec(),
            wav[46..].to_vec(),
        ];
        let chunks = futures_util::stream::iter(
            parts
                .into_iter()
                .map(|part| Ok::<_, std::io::Error>(Bytes::from(part))),
        );
        Body::from_stream(chunks)
    }

    /// An engine of an older version, which does not serve the streamed route
    /// at all.
    async fn no_streaming(State(calls): State<Arc<Mutex<Calls>>>, body: Bytes) -> StatusCode {
        calls.lock().streaming += 1;
        drop(body);
        StatusCode::NOT_FOUND
    }

    async fn initialize_speaker(
        State(calls): State<Arc<Mutex<Calls>>>,
        uri: http::Uri,
    ) -> StatusCode {
        calls
            .lock()
            .initialized
            .push(uri.query().unwrap_or_default().to_owned());
        StatusCode::NO_CONTENT
    }

    /// A local engine, with `/streaming_synthesis` only when `streaming`.
    async fn fixture(streaming_supported: bool) -> Result<Fixture> {
        fixture_with(streaming_supported, false).await
    }

    /// The same engine, with an audio query that takes seconds when
    /// `slow_query`.
    async fn fixture_with(streaming_supported: bool, slow_query: bool) -> Result<Fixture> {
        let calls = Arc::new(Mutex::new(Calls::default()));
        let mut router = Router::new()
            .route("/synthesis", axum::routing::post(synthesis))
            .route(
                "/initialize_speaker",
                axum::routing::post(initialize_speaker),
            );
        router = if slow_query {
            router.route("/audio_query", axum::routing::post(slow_audio_query))
        } else {
            router.route("/audio_query", axum::routing::post(audio_query))
        };
        router = if streaming_supported {
            router.route("/streaming_synthesis", axum::routing::post(streaming))
        } else {
            router.route("/streaming_synthesis", axum::routing::post(no_streaming))
        };
        let router = router.with_state(Arc::clone(&calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move {
            let _served = axum::serve(listener, router).await;
        });
        Ok(Fixture {
            endpoint,
            calls,
            task,
        })
    }

    fn connection(endpoint: &str) -> ene_rpc::Connection {
        ene_rpc::Connection {
            id: "voicevox".into(),
            name: "fixture".into(),
            endpoint: endpoint.into(),
            kind: ene_rpc::ProviderKind::Model.into(),
            adapter: "voicevox".into(),
            enabled: true,
            ..Default::default()
        }
    }

    async fn model(state: &std::path::Path, endpoint: &str) -> Result<crate::model::Model> {
        let db = crate::store::open(state).await?;
        let models = crate::model::Models::new(db, state.to_owned())?;
        let connection = connection(endpoint);
        let selection = ene_rpc::ModelSelection {
            role: ene_rpc::model_selection::Role::Synthesis.into(),
            connection_id: connection.id.clone(),
            model: "3".into(),
            ..Default::default()
        };
        models.model(selection, connection).await
    }

    fn engine() -> Result<Engine> {
        Ok(Engine::new(crate::net::client_builder().build()?))
    }

    #[tokio::test]
    async fn a_streamed_sentence_arrives_before_it_is_finished() -> Result<()> {
        let state = tempfile::tempdir()?;
        let fixture = fixture(true).await?;
        let model = model(state.path(), &fixture.endpoint).await?;
        let cancel = CancellationToken::new();
        let tuning = super::super::Tuning::default();
        let mut stream = Box::pin(synthesize_stream(
            &model,
            "こんにちは",
            "3:ずんだもん（ノーマル）",
            &tuning,
            SynthHints::default(),
            &cancel,
        ));
        let mut audio = Vec::new();
        let mut rate = 0;
        while let Some(part) = stream.next().await {
            let (pcm, source_rate) = part?;
            rate = source_rate;
            audio.extend(pcm);
        }
        assert_eq!(audio, pcm(), "every sample arrives, in order");
        assert_eq!(rate, 24_000);
        let calls = fixture.calls.lock();
        assert_eq!(calls.streaming, 1, "the streamed route answers");
        assert_eq!(calls.synthesis, 0, "the whole sentence is not asked for");
        drop(calls);
        fixture.task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn an_engine_without_streaming_is_asked_for_the_whole_sentence_once() -> Result<()> {
        let state = tempfile::tempdir()?;
        let fixture = fixture(false).await?;
        let model = model(state.path(), &fixture.endpoint).await?;
        let tuning = super::super::Tuning::default();
        for _ in 0..2 {
            let (audio, rate) = synthesize(&model, "こんにちは", "", &tuning).await?;
            assert_eq!(audio, pcm());
            assert_eq!(rate, 24_000);
        }
        let calls = fixture.calls.lock();
        assert_eq!(calls.synthesis, 2);
        assert_eq!(
            calls.streaming, 1,
            "the unsupported route is remembered per endpoint"
        );
        drop(calls);
        fixture.task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_turn_stops_waiting_for_the_audio_query() -> Result<()> {
        let state = tempfile::tempdir()?;
        let fixture = fixture_with(false, true).await?;
        let model = model(state.path(), &fixture.endpoint).await?;
        let tuning = super::super::Tuning::default();
        let cancel = CancellationToken::new();
        let mut stream = Box::pin(synthesize_stream(
            &model,
            "こんにちは",
            "",
            &tuning,
            SynthHints::default(),
            &cancel,
        ));
        let canceller = cancel.clone();
        let waiter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            canceller.cancel();
        });
        // The fixture's query takes seconds, so only the cancellation can end
        // the stream this quickly.
        let part = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .context("the cancelled query did not end the stream")?;
        let error = part
            .context("the stream ended without an answer")?
            .expect_err("the cancelled sentence has no audio");
        assert_eq!(error.to_string(), "speech cancelled");
        waiter.await?;
        fixture.task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_gate_holds_the_synthesis_until_it_is_released() -> Result<()> {
        let state = tempfile::tempdir()?;
        let fixture = fixture(true).await?;
        let model = model(state.path(), &fixture.endpoint).await?;
        let tuning = super::super::Tuning::default();
        let cancel = CancellationToken::new();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let gate: SynthGate = Box::pin(async move {
            let _released = released.await;
        });
        let mut stream = Box::pin(synthesize_stream_gated(
            &model,
            "こんにちは",
            "",
            &tuning,
            SynthHints::default(),
            Some(gate),
            &cancel,
        ));
        // The query runs while the gate is shut, but no synthesis is asked for.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), stream.next())
                .await
                .is_err(),
            "a shut gate holds the sentence"
        );
        {
            let calls = fixture.calls.lock();
            assert_eq!(calls.streaming, 0, "nothing is synthesized behind the gate");
            assert_eq!(calls.synthesis, 0, "nor is the whole sentence asked for");
        }
        release.send(()).expect("the gate is still held");
        let mut audio = Vec::new();
        let mut rate = 0;
        while let Some(part) = stream.next().await {
            let (pcm, source_rate) = part?;
            rate = source_rate;
            audio.extend(pcm);
        }
        assert_eq!(audio, pcm(), "the released sentence arrives as a whole");
        assert_eq!(rate, 24_000);
        let calls = fixture.calls.lock();
        assert_eq!(calls.streaming, 1, "the gate held exactly one request");
        assert_eq!(calls.synthesis, 0);
        drop(calls);
        fixture.task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn the_silence_around_a_chunk_follows_its_place_in_the_sentence() -> Result<()> {
        let state = tempfile::tempdir()?;
        let fixture = fixture(true).await?;
        let model = model(state.path(), &fixture.endpoint).await?;
        let cancel = CancellationToken::new();
        let tuning = super::super::Tuning::default();
        let hints = SynthHints {
            first_chunk: true,
            final_chunk: false,
        };
        for _ in 0..2 {
            let stream = synthesize_stream(&model, "こんにちは", "", &tuning, hints, &cancel);
            tokio::pin!(stream);
            while let Some(part) = stream.next().await {
                drop(part?);
            }
        }
        {
            let calls = fixture.calls.lock();
            for body in &calls.bodies {
                assert_eq!(body["prePhonemeLength"], PRE_PHONEME_LENGTH);
                assert_eq!(body["postPhonemeLength"], POST_PHONEME_LENGTH);
            }
        }
        // A last chunk keeps the engine's own trailing silence.
        let hints = SynthHints {
            first_chunk: false,
            final_chunk: true,
        };
        let stream = synthesize_stream(&model, "こんにちは", "", &tuning, hints, &cancel);
        tokio::pin!(stream);
        while let Some(part) = stream.next().await {
            drop(part?);
        }
        {
            let calls = fixture.calls.lock();
            let last = calls.bodies.last().expect("a request");
            assert_eq!(last["prePhonemeLength"], 0.1);
            assert_eq!(last["postPhonemeLength"], 0.1);
        }
        fixture.task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn a_style_is_loaded_once_and_remembered() -> Result<()> {
        let state = tempfile::tempdir()?;
        let fixture = fixture(false).await?;
        let model = model(state.path(), &fixture.endpoint).await?;
        let engine = engine()?;
        engine
            .warm_speaker(&model, "8:春日部つむぎ（ノーマル）")
            .await?;
        engine
            .warm_speaker(&model, "8:春日部つむぎ（ノーマル）")
            .await?;
        assert!(engine.warm_speaker(&model, "3:ずんだもん").await.is_ok());
        let initialized = fixture.calls.lock().initialized.clone();
        assert_eq!(
            initialized,
            [
                "speaker=8&skip_reinit=true".to_owned(),
                "speaker=3&skip_reinit=true".to_owned()
            ]
        );
        fixture.task.abort();
        Ok(())
    }
}
