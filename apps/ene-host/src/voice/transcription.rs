//! Transcription: capture resampled to 16 kHz, then one engine call.

use super::{TRANSCRIPTION_RATE, options::Options};
use crate::model::{Model, Models};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_rpc::pcm::{encode_wav, resample_pcm16_mono};
use rig_core::transcription::TranscriptionRequestBuilder;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A raw transcription answer is text, so it is bounded like one.
const MAX_TEXT_BYTES: usize = 1024 * 1024;
const DEFAULT_STT_PATH: &str = "/audio/transcriptions";

pub(crate) async fn transcribe(
    models: &Models,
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
        let pcm_base64 = tokio::task::spawn_blocking(move || STANDARD.encode(&pcm))
            .await
            .context("audio encoding task failed")?;
        let (reply, events, _) = plugin
            .invoke(
                ene_plugin::Operation::Transcribe {
                    request: ene_plugin::TranscriptionRequest {
                        endpoint: plugin.endpoint().to_owned(),
                        options: plugin.options.clone(),
                        model: model.selection.model.clone(),
                        pcm_base64,
                        sample_rate: TRANSCRIPTION_RATE,
                        language,
                    },
                },
                cancel,
            )
            .await?;
        if let Some(text) = events.into_iter().find_map(|event| match event {
            ene_plugin::Event::Transcription {
                text,
                is_final: true,
            } => Some(text),
            _ => None,
        }) {
            return Ok(text);
        }
        let reply: ene_plugin::TranscriptionResult = serde_json::from_value(reply)?;
        return Ok(reply.text);
    }
    if model.raw_transcription {
        return raw_stt(models, model, &pcm, &options, cancel).await;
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

/// `Protocol::Raw`: the endpoint takes a WAV body and answers plain UTF-8 text.
async fn raw_stt(
    models: &Models,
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
    let mut request = http::Request::post(url)
        .header(http::header::CONTENT_TYPE, "application/octet-stream")
        .header(http::header::ACCEPT, "text/plain");
    if model.connection.kind != ene_rpc::ProviderKind::Plugin
        && let Some(secret) = models.credential(&model.connection).await?
    {
        let mut value = http::HeaderValue::from_str(&format!("Bearer {secret}"))?;
        value.set_sensitive(true);
        request = request.header(http::header::AUTHORIZATION, value);
    }
    let request = request.body(bytes::Bytes::from(wav))?;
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

/// Encodes PCM as a WAV at the transcription rate off the async runtime: an
/// interim pass runs this while the speaker is still talking, so it must not
/// hold a worker thread hostage.
async fn encode_wav_16k(pcm: Vec<u8>) -> Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || encode_wav(TRANSCRIPTION_RATE, &pcm))
        .await
        .context("audio encoding task failed")?
}
