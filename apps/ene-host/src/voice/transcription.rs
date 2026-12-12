//! Transcription: capture resampled to 16 kHz, then one engine call.

use super::wav::encode_wav;
use super::{TRANSCRIPTION_RATE, options::Options};
use crate::error::invalid;
use crate::local::catalog::Engine;
use crate::model::{Adapter, Model};
use anyhow::{Context, Result, ensure};
use ene_rpc::pcm::resample_pcm16_mono;
use rig_core::transcription::TranscriptionRequestBuilder;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A raw transcription answer is text, so it is bounded like one.
const MAX_TEXT_BYTES: usize = 1024 * 1024;
const DEFAULT_STT_PATH: &str = "/audio/transcriptions";

pub(crate) async fn transcribe(
    model: &Model,
    rate: u32,
    pcm: Vec<u8>,
    cancel: &CancellationToken,
) -> Result<String> {
    let pcm = if rate == TRANSCRIPTION_RATE {
        pcm
    } else {
        tokio::task::spawn_blocking(move || resample_pcm16_mono(&pcm, rate, TRANSCRIPTION_RATE))
            .await
            .context("audio resampling task failed")??
    };
    let options = Options::parse(&model.connection)?;
    let language = model.params.language().map(str::to_owned);
    let transcript = match &model.adapter {
        Adapter::Plugin(plugin) => {
            let wav = encode_wav_16k(&pcm)?;
            return plugin
                .transcribe(&model.selection.model, wav, language, cancel)
                .await;
        }
        Adapter::Raw(_) => return raw_stt(model, &pcm, &options, cancel).await,
        Adapter::Local(Engine::Speech, _) => {
            return speech_stt(model, pcm, language, &model.params.keywords, cancel).await;
        }
        Adapter::Local(Engine::Llama, _) => return llama_stt(model, pcm, language, cancel).await,
        Adapter::Local(Engine::Whisper, _) => {
            return whisper_stt(model, pcm, language, cancel).await;
        }
        Adapter::Voicevox | Adapter::Local(Engine::Voicevox, _) => {
            return Err(invalid("role requires a transcription model"));
        }
        Adapter::Native(_) | Adapter::Compatible(_) => match model.gemini() {
            Some(provider) => provider.transcription(&model.selection.model).erase(),
            None => model
                .openai()?
                .transcription(&model.selection.model)
                .erase(),
        },
    };
    let mut request =
        TranscriptionRequestBuilder::new(encode_wav_16k(&pcm)?).filename(Some("input.wav".into()));
    if let Some(language) = language {
        request = request.language(language);
    }
    let reply = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("transcription cancelled")),
        result = transcript.call(request.build()) => result.map_err(crate::model::provider_error)?,
    };
    Ok(reply.text)
}

/// The package's `raw` route: the endpoint takes a WAV body and answers plain
/// UTF-8 text. The package's HTTP client attaches the credential.
async fn raw_stt(
    model: &Model,
    pcm: &[u8],
    options: &Options,
    cancel: &CancellationToken,
) -> Result<String> {
    use rig_core::http_client::HttpClientExt as _;
    let url = format!(
        "{}{}",
        model.endpoint.trim_end_matches('/'),
        options.path(DEFAULT_STT_PATH)
    );
    let wav = encode_wav_16k(pcm)?;
    let request = http::Request::post(url)
        .header(http::header::CONTENT_TYPE, "application/octet-stream")
        .header(http::header::ACCEPT, "text/plain")
        .body(bytes::Bytes::from(wav))?;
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
    let body = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("transcription cancelled")),
        result = tokio::time::timeout(Duration::from_secs(60), read) => result??,
    };
    let text = std::str::from_utf8(&body).context("the transcript is not UTF-8")?;
    Ok(text.trim().to_owned())
}

/// The host's own llama.cpp server hearing through an audio projector: the
/// OpenAI transcription route, answering `{"text": ...}`. No prompt is sent,
/// since some models echo it back.
async fn llama_stt(
    model: &Model,
    pcm: Vec<u8>,
    language: Option<String>,
    cancel: &CancellationToken,
) -> Result<String> {
    let wav = encode_wav_16k(&pcm)?;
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
    let text = post_form(model, url, &fields, &wav, cancel).await?;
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

/// The host's own whisper.cpp server: a multipart form on `/inference` that
/// answers `{"text": ...}`.
async fn whisper_stt(
    model: &Model,
    pcm: Vec<u8>,
    language: Option<String>,
    cancel: &CancellationToken,
) -> Result<String> {
    let wav = encode_wav_16k(&pcm)?;
    let fields = [
        ("response_format", "json"),
        ("temperature", "0"),
        ("language", language.as_deref().unwrap_or("auto")),
    ];
    let url = format!("{}/inference", model.endpoint.trim_end_matches('/'));
    post_form(model, url, &fields, &wav, cancel).await
}

/// The host's own speech.cpp server: a multipart form on the OpenAI
/// transcription route, answering `{"text": ...}`. No `model` field is sent:
/// the server holds one model, and answers 404 when a name does not match the
/// GGUF's internal id, while omitting the field is accepted.
async fn speech_stt(
    model: &Model,
    pcm: Vec<u8>,
    language: Option<String>,
    keywords: &[String],
    cancel: &CancellationToken,
) -> Result<String> {
    let wav = encode_wav_16k(&pcm)?;
    let fields = speech_fields(language.as_deref(), keywords);
    let url = format!(
        "{}/audio/transcriptions",
        model.endpoint.trim_end_matches('/')
    );
    post_form(model, url, &fields, &wav, cancel).await
}

/// The form fields a speech.cpp transcription carries: its answer shape, an
/// optional language and the hint words that fit on one line each.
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
async fn post_form(
    model: &Model,
    url: String,
    fields: &[(&str, &str)],
    wav: &[u8],
    cancel: &CancellationToken,
) -> Result<String> {
    use rig_core::http_client::HttpClientExt as _;
    let mut boundary = [0_u8; 12];
    getrandom::fill(&mut boundary).map_err(|_| anyhow::anyhow!("random boundary unavailable"))?;
    let boundary = format!("ene{}", hex::encode(boundary));
    let body = multipart(&boundary, fields, wav);
    let request = http::Request::post(url)
        .header(
            http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(bytes::Bytes::from(body))?;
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
    let body = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("transcription cancelled")),
        result = tokio::time::timeout(Duration::from_secs(120), read) => result??,
    };
    #[derive(serde::Deserialize)]
    struct Reply {
        text: String,
    }
    let reply: Reply = serde_json::from_slice(&body).context("the transcript is not JSON")?;
    Ok(reply.text.trim().to_owned())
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

/// Encodes PCM as a WAV at the transcription rate.
///
/// The encoder is a 44-byte header and one copy, so it runs in place: hopping
/// to a blocking thread would cost more than the copy an interim pass makes
/// while the speaker is still talking.
fn encode_wav_16k(pcm: &[u8]) -> Result<Vec<u8>> {
    encode_wav(TRANSCRIPTION_RATE, pcm)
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
