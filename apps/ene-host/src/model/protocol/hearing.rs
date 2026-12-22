//! How a server on OpenAI's protocol hears a recording.
//!
//! The transcription route is the one every such server serves, so most of them
//! take it as it is. A server that answers something else - a raw body, or one
//! of the host's own engines with its own dialect - is asked in its own words
//! here, and nowhere else.

use super::language_of;
use crate::{local::catalog, model::Model, voice::options::Options};
use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use rig_core::http_client::HttpClientExt as _;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A transcription answer is text, so it is bounded like one.
const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// How long a server may take to hear one recording.
const TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_STT_PATH: &str = "/audio/transcriptions";

/// How one server hears a recording.
#[derive(Clone, Copy)]
pub(crate) enum Hearing {
    /// The transcription route every OpenAI-compatible server serves.
    OpenAi,
    /// A raw WAV body, answered as plain text.
    Raw,
    /// llama.cpp through an audio projector.
    Llama,
    /// whisper.cpp.
    Whisper,
    /// speech.cpp.
    Speech,
}

impl Hearing {
    /// How a model the host runs itself hears a recording, or `None` for an
    /// engine that hears none.
    pub(crate) fn of(engine: Option<catalog::Engine>) -> Option<Self> {
        Some(match engine? {
            catalog::Engine::Llama => Self::Llama,
            catalog::Engine::Whisper => Self::Whisper,
            catalog::Engine::Speech => Self::Speech,
            catalog::Engine::Voicevox => return None,
        })
    }

    /// The wording this server's embedding model expects before a search query
    /// and before a stored document, when it expects one: a model the host runs
    /// itself was trained with it.
    pub(super) fn prefixes(self, model: &str) -> (&'static str, &'static str) {
        match self {
            Self::Llama | Self::Whisper | Self::Speech => catalog::spec(model)
                .map_or(("", ""), |spec| (spec.query_prefix, spec.document_prefix)),
            Self::OpenAi | Self::Raw => ("", ""),
        }
    }
}

/// The `raw` route: the endpoint takes a WAV body and answers plain UTF-8 text.
pub(super) async fn raw(model: &Model, pcm: &[u8], cancel: &CancellationToken) -> Result<String> {
    let options = Options::parse(&model.connection)?;
    let url = format!(
        "{}{}",
        model.endpoint.trim_end_matches('/'),
        options.path(DEFAULT_STT_PATH)
    );
    let request = http::Request::post(url)
        .header(http::header::CONTENT_TYPE, "application/octet-stream")
        .header(http::header::ACCEPT, "text/plain")
        .body(Bytes::from(super::transcription_wav(pcm)?))?;
    let body = answer(model, request, Duration::from_secs(60), cancel).await?;
    let text = std::str::from_utf8(&body).context("the transcript is not UTF-8")?;
    Ok(text.trim().to_owned())
}

/// llama.cpp hearing through an audio projector: the OpenAI transcription
/// route, answering `{"text": ...}`. No prompt is sent, since some models echo
/// it back.
pub(super) async fn llama(model: &Model, pcm: &[u8], cancel: &CancellationToken) -> Result<String> {
    let language = language_of(model);
    let mut fields = vec![
        ("model", model.selection.model.as_str()),
        ("response_format", "json"),
    ];
    if let Some(language) = language.as_deref() {
        fields.push(("language", language));
    }
    let url = format!(
        "{}/audio/transcriptions",
        model.endpoint.trim_end_matches('/')
    );
    let text = form(model, url, &fields, pcm, cancel).await?;
    Ok(asr_text(&text).to_owned())
}

/// The transcript without the `language Japanese<asr_text>` header and
/// closing tag Qwen3-ASR may wrap it in.
fn asr_text(text: &str) -> &str {
    let text = text
        .rsplit_once("<asr_text>")
        .map_or(text, |(_, rest)| rest)
        .trim();
    text.strip_suffix("</asr_text>").unwrap_or(text).trim()
}

/// whisper.cpp: a multipart form on `/inference` that answers `{"text": ...}`.
pub(super) async fn whisper(
    model: &Model,
    pcm: &[u8],
    cancel: &CancellationToken,
) -> Result<String> {
    let language = language_of(model);
    let fields = [
        ("response_format", "json"),
        ("temperature", "0"),
        ("language", language.as_deref().unwrap_or("auto")),
    ];
    let url = format!("{}/inference", model.endpoint.trim_end_matches('/'));
    form(model, url, &fields, pcm, cancel).await
}

/// speech.cpp: a multipart form on the OpenAI transcription route, answering
/// `{"text": ...}`.
pub(super) async fn speech(
    model: &Model,
    pcm: &[u8],
    cancel: &CancellationToken,
) -> Result<String> {
    let language = language_of(model);
    let fields = speech_fields(language.as_deref(), &model.params.keywords);
    let url = format!(
        "{}/audio/transcriptions",
        model.endpoint.trim_end_matches('/')
    );
    form(model, url, &fields, pcm, cancel).await
}

/// The form fields a speech.cpp transcription carries: its answer shape, an
/// optional language and the hint words that fit on one line each. No `model`
/// field is sent: the server holds one model, and answers 404 when a name does
/// not match the GGUF's internal id, while omitting the field is accepted.
fn speech_fields<'a>(
    language: Option<&'a str>,
    keywords: &'a [String],
) -> Vec<(&'static str, &'a str)> {
    let mut fields: Vec<(&'static str, &'a str)> = vec![("response_format", "json")];
    if let Some(language) = language.filter(|language| !language.is_empty()) {
        fields.push(("language", language));
    }
    for keyword in keywords
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|keyword| !keyword.is_empty() && !keyword.contains('\n') && !keyword.contains('\r'))
    {
        fields.push(("keywords[]", keyword));
    }
    fields
}

/// Posts the WAV and `fields` as a multipart form and reads the `text` of a
/// JSON answer.
async fn form(
    model: &Model,
    url: String,
    fields: &[(&str, &str)],
    pcm: &[u8],
    cancel: &CancellationToken,
) -> Result<String> {
    let mut boundary = [0_u8; 12];
    getrandom::fill(&mut boundary).map_err(|_| anyhow::anyhow!("random boundary unavailable"))?;
    let boundary = format!("ene{}", hex::encode(boundary));
    let body = multipart(&boundary, fields, &super::transcription_wav(pcm)?);
    let request = http::Request::post(url)
        .header(
            http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Bytes::from(body))?;
    let body = answer(model, request, TIMEOUT, cancel).await?;
    #[derive(serde::Deserialize)]
    struct Reply {
        text: String,
    }
    let reply: Reply = serde_json::from_slice(&body).context("the transcript is not JSON")?;
    Ok(reply.text.trim().to_owned())
}

/// Sends `request` and reads the answer the server gives: bounded like text,
/// within `timeout`, and given up when the turn is cancelled.
async fn answer(
    model: &Model,
    request: http::Request<Bytes>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let read = async {
        let response = model
            .http
            .send_streaming(request)
            .await
            .map_err(|_| anyhow::anyhow!("the transcription endpoint is unreachable"))?;
        ensure!(
            response.status().is_success(),
            "the transcription endpoint rejected the audio: {}",
            response.status()
        );
        crate::model::read_stream(response, MAX_TEXT_BYTES).await
    };
    tokio::select! {
        () = cancel.cancelled() => Err(crate::error::denied("transcription cancelled")),
        result = tokio::time::timeout(timeout, read) => result?,
    }
}

/// A `multipart/form-data` body with text `fields` and the WAV as `file`.
fn multipart(boundary: &str, fields: &[(&str, &str)], wav: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"input.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_qwen3_asr_header_is_removed() {
        assert_eq!(
            asr_text("language Japanese<asr_text>こんにちは"),
            "こんにちは"
        );
        assert_eq!(asr_text("<asr_text> hello </asr_text>"), "hello");
        assert_eq!(asr_text("plain text"), "plain text");
        assert_eq!(asr_text("language None<asr_text>"), "");
    }

    #[test]
    fn speech_fields_carry_no_model_and_only_one_line_keywords() {
        let keywords: Vec<String> = [
            "ene",
            "  坂本さん  ",
            "",
            "   ",
            "two\nlines",
            "carriage\rreturn",
        ]
        .iter()
        .map(|keyword| (*keyword).to_owned())
        .collect();
        let fields = speech_fields(Some("ja"), &keywords);
        assert_eq!(fields[0], ("response_format", "json"));
        assert!(fields.contains(&("language", "ja")));
        assert!(fields.contains(&("keywords[]", "ene")));
        assert!(fields.contains(&("keywords[]", "坂本さん")));
        // The empty and the line-broken hints are dropped, never sent.
        assert_eq!(
            fields
                .iter()
                .filter(|(name, _)| *name == "keywords[]")
                .count(),
            2
        );
        // speech.cpp rejects a model name that does not match the GGUF it
        // holds, so none is sent.
        assert!(!fields.iter().any(|(name, _)| *name == "model"));
        // Without a language and hints the form carries its shape alone.
        assert_eq!(speech_fields(None, &[]), vec![("response_format", "json")]);
    }
}
