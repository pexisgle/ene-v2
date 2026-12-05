//! Transcription: capture resampled to 16 kHz, then one engine call.

use super::wav::encode_wav;
use super::{TRANSCRIPTION_RATE, options::Options};
use crate::model::Model;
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
    let language = options.language();
    if let Some(plugin) = model.plugin() {
        let wav = encode_wav_16k(pcm).await?;
        return plugin
            .transcribe(&model.selection.model, wav, language, cancel)
            .await;
    }
    if model.connection.adapter == "raw" {
        return raw_stt(model, &pcm, &options, cancel).await;
    }
    if model.connection.adapter == crate::local::ADAPTER {
        return whisper_stt(model, pcm, language, cancel).await;
    }
    let mut request = TranscriptionRequestBuilder::new(encode_wav_16k(pcm).await?)
        .filename(Some("input.wav".into()));
    if let Some(language) = language {
        request = request.language(language);
    }
    let request = request.build();
    let transcript = if let Some(provider) = model.gemini() {
        provider.transcription(&model.selection.model).erase()
    } else {
        model
            .openai()?
            .transcription(&model.selection.model)
            .erase()
    };
    let reply = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("transcription cancelled")),
        result = transcript.call(request) => result.map_err(crate::model::provider_error)?,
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
    let wav = encode_wav_16k(pcm.to_vec()).await?;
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

/// The host's own whisper.cpp server: a multipart form on `/inference` that
/// answers `{"text": ...}`.
async fn whisper_stt(
    model: &Model,
    pcm: Vec<u8>,
    language: Option<String>,
    cancel: &CancellationToken,
) -> Result<String> {
    use rig_core::http_client::HttpClientExt as _;
    let wav = encode_wav_16k(pcm).await?;
    let mut boundary = [0_u8; 12];
    getrandom::fill(&mut boundary).map_err(|_| anyhow::anyhow!("random boundary unavailable"))?;
    let boundary = format!("ene{}", hex::encode(boundary));
    let body = multipart(
        &boundary,
        &[
            ("response_format", "json"),
            ("temperature", "0"),
            ("language", language.as_deref().unwrap_or("auto")),
        ],
        &wav,
    );
    let request = http::Request::post(format!(
        "{}/inference",
        model.endpoint.trim_end_matches('/')
    ))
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

/// Encodes PCM as a WAV at the transcription rate off the async runtime: an
/// interim pass runs this while the speaker is still talking, so it must not
/// hold a worker thread hostage.
async fn encode_wav_16k(pcm: Vec<u8>) -> Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || encode_wav(TRANSCRIPTION_RATE, &pcm))
        .await
        .context("audio encoding task failed")?
}
