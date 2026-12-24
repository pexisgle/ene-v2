//! Speaks through a VOICEVOX-compatible engine: the host's own local one, or
//! any other the operator points a connection at.
//!
//! A spoken answer waits for this engine, so everything here keeps that wait
//! short: a style is loaded before the first sentence needs it, and the samples
//! of a long sentence arrive as the engine produces them.

use super::speaker::Voice;
use crate::{
    model::{Server, provider_error},
    settings::{self, Values},
};
use anyhow::{Context as _, Result};
use bytes::Bytes;
use ene_rpc as w;
use rig_core::http_client::{HttpClientExt as _, StreamingResponse};
use serde_json::Value;
use std::{ops::RangeInclusive, time::Duration};

/// How long loading one style may take.
const WARM_TIMEOUT: Duration = Duration::from_secs(2);
/// The audio the engine streams in one piece of a long sentence, in seconds.
///
/// Each piece costs the engine a fixed overhead, so short pieces trade speed
/// for the first sound. The CPU engine 0.26 on a laptop streamed 9 s of speech
/// at 1.23 times real time in 0.3 s pieces, which starved playback all through
/// the sentence; 1 s pieces ran at 0.72 times real time and spoke within 0.9 s.
const SEGMENT_LENGTH: &str = "1";
/// The silence the engine leaves before every sentence: enough to keep the
/// first phoneme from clipping, no more. The silence after a sentence is the
/// engine's own, and it is the pause the listener hears.
const PRE_PHONEME_LENGTH: f64 = 0.01;
/// The style a voice that names none speaks in.
const DEFAULT_STYLE: &str = "3";
/// The body of a request read at once is bounded like the audio it answers.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// What VOICEVOX reads from a voice: the setting, how the settings page shows it,
/// what stands while nothing is saved, the range the engine accepts, and the
/// field of the audio query it sets.
const TUNING: [(&str, &str, &str, RangeInclusive<f64>, &str); 4] = [
    ("speed", "速さ", "1", 0.5..=2.0, "speedScale"),
    ("pitch", "音高", "0", -0.15..=0.15, "pitchScale"),
    ("intonation", "抑揚", "1", 0.0..=2.0, "intonationScale"),
    ("volume", "音量", "1", 0.0..=2.0, "volumeScale"),
];

/// The settings a voice of the engine declares.
pub(crate) fn settings() -> Vec<w::SettingField> {
    TUNING
        .into_iter()
        .map(|(key, label, default, range, _)| settings::number(key, label, default, range))
        .collect()
}

/// Loads a style in the engine before the first sentence needs it.
///
/// The request is repeatable, so nothing has to remember which styles an engine
/// already holds, and it goes through the connection's own client like every
/// other request.
pub(crate) async fn warm(server: &Server, voice: &Voice) -> Result<()> {
    let style = voice.speaker_or(DEFAULT_STYLE);
    let query = [("speaker", style), ("skip_reinit", "true")];
    let request = post(server, "initialize_speaker", &query)?.body(Bytes::new())?;
    tokio::time::timeout(WARM_TIMEOUT, server.send(request)).await??;
    Ok(())
}

/// The engine's speaker styles, grouped by speaker.
pub(crate) async fn voices(server: &Server) -> Result<Vec<w::VoiceInfo>> {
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
    let request = http::Request::get(format!("{}/speakers", server.base())).body(Bytes::new())?;
    let speakers: Vec<Speaker> = serde_json::from_slice(&server.fetch(request, MAX_ANSWER).await?)?;
    Ok(speakers
        .into_iter()
        .flat_map(|speaker| {
            speaker.styles.into_iter().map(move |style| w::VoiceInfo {
                id: style.id.to_string(),
                label: style.name,
                group: speaker.name.clone(),
                ..Default::default()
            })
        })
        .collect())
}

/// One sentence, spoken as the engine synthesizes it.
///
/// An older engine does not serve the streaming route, and answers the whole
/// sentence at once instead.
pub(crate) async fn synthesize(
    server: &Server,
    text: &str,
    voice: &Voice,
) -> Result<StreamingResponse> {
    let speaker = ("speaker", voice.speaker_or(DEFAULT_STYLE));
    let sentence = Bytes::from(audio_query(server, speaker, text, voice).await?.to_string());
    let ask = |route, query: &[(&str, &str)]| -> Result<_> {
        Ok(post(server, route, query)?
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(sentence.clone())?)
    };
    let pieces = [("segment_length", SEGMENT_LENGTH), speaker];
    let streaming = ask("streaming_synthesis", &pieces)?;
    match server.client().send_streaming(streaming).await {
        Err(error) if error.non_success_status() == Some(http::StatusCode::NOT_FOUND) => {
            server.send(ask("synthesis", &[speaker])?).await
        }
        answer => answer.map_err(provider_error),
    }
}

/// A request to one route of the engine, which takes everything but a sentence's
/// audio query in the address.
fn post(server: &Server, route: &str, query: &[(&str, &str)]) -> Result<http::request::Builder> {
    let url = url::Url::parse_with_params(&format!("{}/{route}", server.base()), query)?;
    Ok(http::Request::post(url.as_str()))
}

/// The engine's own audio query, with the character's tuning.
async fn audio_query(
    server: &Server,
    speaker: (&str, &str),
    text: &str,
    voice: &Voice,
) -> Result<Value> {
    let request = post(server, "audio_query", &[speaker, ("text", text)])?.body(Bytes::new())?;
    let mut query: Value = serde_json::from_slice(&server.fetch(request, MAX_ANSWER).await?)?;
    let fields = query
        .as_object_mut()
        .context("invalid VOICEVOX audio query")?;
    fields.insert("outputStereo".into(), false.into());
    let declared = self::settings();
    let values = Values::of(&declared, &voice.settings);
    for (key, .., field) in TUNING {
        if let Some(value) = values.number(key) {
            fields.insert(field.into(), value.into());
        }
    }
    // Every sentence follows silence of its own: the engine's trailing silence
    // is the pause between two sentences and at the end of the utterance.
    fields.insert("prePhonemeLength".into(), PRE_PHONEME_LENGTH.into());
    Ok(query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::{Pcm, wav};
    use axum::{Json, Router, body::Body, extract::State, response::IntoResponse};
    use futures_util::StreamExt as _;
    use http::StatusCode;
    use serde_json::json;
    use std::sync::Arc;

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
        calls: Arc<parking_lot::Mutex<Calls>>,
        task: tokio::task::AbortHandle,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// The PCM a fixture speaks, and the WAV it answers with.
    fn pcm() -> Vec<u8> {
        (0..64u8).collect()
    }

    fn clip() -> Vec<u8> {
        wav::encode_wav(24_000, &pcm())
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

    fn record(calls: &Arc<parking_lot::Mutex<Calls>>, body: &Bytes) {
        let mut calls = calls.lock();
        calls.bodies.push(
            serde_json::from_slice(body).unwrap_or_else(|_| Value::Object(Default::default())),
        );
    }

    /// Answers with the whole sentence at once, as an engine without
    /// `/streaming_synthesis` does.
    async fn synthesis(
        State(calls): State<Arc<parking_lot::Mutex<Calls>>>,
        body: Bytes,
    ) -> impl IntoResponse {
        calls.lock().synthesis += 1;
        record(&calls, &body);
        clip()
    }

    /// Answers with the sentence in several pieces, each a separate HTTP chunk.
    async fn streaming(
        State(calls): State<Arc<parking_lot::Mutex<Calls>>>,
        body: Bytes,
    ) -> impl IntoResponse {
        calls.lock().streaming += 1;
        record(&calls, &body);
        let wav = clip();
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
    async fn no_streaming(
        State(calls): State<Arc<parking_lot::Mutex<Calls>>>,
        body: Bytes,
    ) -> StatusCode {
        calls.lock().streaming += 1;
        drop(body);
        StatusCode::NOT_FOUND
    }

    async fn initialize_speaker(
        State(calls): State<Arc<parking_lot::Mutex<Calls>>>,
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
        let calls = Arc::new(parking_lot::Mutex::new(Calls::default()));
        let route = if streaming_supported {
            axum::routing::post(streaming)
        } else {
            axum::routing::post(no_streaming)
        };
        let router = Router::new()
            .route("/synthesis", axum::routing::post(synthesis))
            .route("/streaming_synthesis", route)
            .route(
                "/initialize_speaker",
                axum::routing::post(initialize_speaker),
            )
            .route("/audio_query", axum::routing::post(audio_query))
            .with_state(Arc::clone(&calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move {
            let _served = axum::serve(listener, router).await;
        })
        .abort_handle();
        Ok(Fixture {
            endpoint,
            calls,
            task,
        })
    }

    /// The server a VOICEVOX connection reaches, at `endpoint`.
    fn server(endpoint: &str) -> Result<Server> {
        Server::new(
            crate::model::adapters::VOICEVOX,
            endpoint,
            None,
            crate::net::client_builder().build()?,
            None,
        )
    }

    /// One sentence read as the whole clip it makes up.
    async fn sentence(server: &Server, text: &str, voice: &Voice) -> Result<Pcm> {
        let mut parts = wav::stream(synthesize(server, text, voice));
        let mut clip = Pcm::default();
        while let Some(part) = parts.next().await {
            let piece = part?;
            clip.rate = piece.rate;
            clip.bytes.extend(piece.bytes);
        }
        Ok(clip)
    }

    #[tokio::test]
    async fn a_streamed_sentence_arrives_before_it_is_finished() -> Result<()> {
        let fixture = fixture(true).await?;
        let server = server(&fixture.endpoint)?;
        let voice = Voice {
            speaker: "3".into(),
            ..Default::default()
        };
        let clip = sentence(&server, "こんにちは", &voice).await?;
        assert_eq!(clip.bytes, pcm(), "every sample arrives, in order");
        assert_eq!(clip.rate, 24_000);
        let calls = fixture.calls.lock();
        assert_eq!(calls.streaming, 1, "the streamed route answers");
        assert_eq!(calls.synthesis, 0, "the whole sentence is not asked for");
        Ok(())
    }

    #[tokio::test]
    async fn an_engine_without_streaming_is_asked_for_the_whole_sentence() -> Result<()> {
        let fixture = fixture(false).await?;
        let server = server(&fixture.endpoint)?;
        let voice = Voice::default();
        for _ in 0..2 {
            let clip = sentence(&server, "こんにちは", &voice).await?;
            assert_eq!(clip.bytes, pcm());
            assert_eq!(clip.rate, 24_000);
        }
        let calls = fixture.calls.lock();
        assert_eq!(calls.synthesis, 2, "the whole sentence answers each time");
        assert_eq!(
            calls.streaming, 2,
            "the route the engine does not serve costs one request per sentence"
        );
        Ok(())
    }

    #[tokio::test]
    async fn every_sentence_asks_for_its_own_leading_silence_only() -> Result<()> {
        let fixture = fixture(true).await?;
        let server = server(&fixture.endpoint)?;
        let voice = Voice::default();
        for _ in 0..2 {
            sentence(&server, "こんにちは", &voice).await?;
        }
        let calls = fixture.calls.lock();
        assert_eq!(calls.bodies.len(), 2, "one request per sentence");
        for body in &calls.bodies {
            assert_eq!(body["prePhonemeLength"], PRE_PHONEME_LENGTH);
            // The engine's own trailing silence is the pause the listener
            // hears, so it is left exactly as the engine asked for it.
            assert_eq!(body["postPhonemeLength"], 0.1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_style_is_loaded_through_the_connections_client_every_time() -> Result<()> {
        let fixture = fixture(false).await?;
        let server = server(&fixture.endpoint)?;
        let voice = Voice {
            speaker: "8".into(),
            ..Default::default()
        };
        warm(&server, &voice).await?;
        warm(&server, &voice).await?;
        warm(&server, &Voice::default()).await?;
        assert_eq!(
            fixture.calls.lock().initialized,
            [
                "speaker=8&skip_reinit=true".to_owned(),
                "speaker=8&skip_reinit=true".to_owned(),
                "speaker=3&skip_reinit=true".to_owned()
            ],
            "the request is repeatable, so nothing remembers the styles"
        );
        Ok(())
    }
}
