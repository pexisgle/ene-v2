//! Synthesis: one call per sentence, normalized to the wire rate.

use super::Tuning;
use crate::model::Model;
use anyhow::{Context as _, Result, ensure};
use futures_util::{Stream, StreamExt};
use rig_core::audio_generation::AudioGenerationRequestBuilder;
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Asks the configured engine for one sentence of speech.
///
/// The answer is 16-bit mono PCM at the engine's own rate; the caller converts
/// it to the wire rate once per utterance.
pub(crate) async fn synthesize(
    model: &Model,
    text: &str,
    voice: String,
    tuning: &Tuning,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, u32)> {
    let stream = samples(model, text, voice, tuning, cancel);
    tokio::pin!(stream);
    let mut clip = Vec::new();
    let mut rate = 0;
    while let Some(part) = stream.next().await {
        let (pcm, source_rate) = part?;
        rate = source_rate;
        ensure!(
            clip.len() + pcm.len() <= MAX_AUDIO,
            "speech exceeds audio budget"
        );
        clip.extend(pcm);
    }
    ensure!(rate != 0, "provider returned no audio");
    Ok((clip, rate))
}

/// PCM yielded by the provider before the rest of this sentence has been synthesized.
pub(super) fn samples<'a>(
    model: &'a Model,
    text: &'a str,
    voice: String,
    tuning: &'a Tuning,
    cancel: &'a CancellationToken,
) -> impl Stream<Item = Result<(Vec<u8>, u32)>> + 'a {
    async_stream::try_stream! {
        let speech = async {
            if let Some(plugin) = model.plugin() {
                plugin.synthesize(&model.selection.model, &voice, text, tuning, cancel).await
            } else if model.is_voicevox() {
                super::voicevox::synthesize(model, text, &voice, tuning).await
            } else {
                buffered(model, text, voice.clone(), tuning, cancel).await
            }
        };
        let clip = tokio::select! {
            () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
            clip = speech => clip,
        }?;
        yield clip;
    }
}

async fn buffered(
    model: &Model,
    text: &str,
    voice: String,
    tuning: &Tuning,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, u32)> {
    if let Some(provider) = model.gemini() {
        let voice = if voice.trim().is_empty() {
            "Kore"
        } else {
            voice.trim()
        };
        let request = AudioGenerationRequestBuilder::new(text, voice).build();
        let generation = provider
            .audio_generation(&model.selection.model)
            .call(request);
        let response = tokio::select! {
            () = cancel.cancelled() => return Err(crate::error::denied("speech cancelled")),
            result = generation => result.map_err(crate::model::provider_error)?,
        };
        return decode_wav_async(response.audio).await;
    }
    openai_speech(model, text, voice, tuning, cancel).await
}

/// Decodes engine WAV audio off the async runtime; a long clip would otherwise
/// stall every other speech and transcription task on the worker.
async fn decode_wav_async(data: Vec<u8>) -> Result<(Vec<u8>, u32)> {
    tokio::task::spawn_blocking(move || ene_rpc::pcm::decode_wav(&data))
        .await
        .context("audio decoding task failed")?
}

pub(crate) const MAX_AUDIO: usize = 12 * 1024 * 1024;

/// OpenAI-compatible speech.
async fn openai_speech(
    model: &Model,
    text: &str,
    voice: String,
    tuning: &Tuning,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, u32)> {
    let voice = if voice.trim().is_empty() {
        "alloy"
    } else {
        voice.trim()
    };
    let name = &*model.selection.model;
    let mut extra = json!({"response_format": "pcm"});
    if !tuning.style.is_empty() {
        // The engines that accept a prose style read it as delivery instructions.
        extra["instructions"] = json!(tuning.style);
    }
    let request = AudioGenerationRequestBuilder::new(text, voice)
        .additional_params(extra)
        .speed(tuning.speed);
    let provider = model.openai()?;
    let response = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("speech cancelled")),
        result = provider.audio_generation(name).call(request.build()) => result.map_err(crate::model::provider_error)?,
    };
    if response.audio.starts_with(b"RIFF") {
        decode_wav_async(response.audio).await
    } else {
        Ok((response.audio, super::WIRE_RATE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuning_keeps_the_speed_the_engines_accept() {
        let tuning = Tuning::default().with_speed(3.0);
        assert_eq!(tuning.speed, 1.0);
        let tuning = Tuning::default().with_speed(1.25);
        assert_eq!(tuning.speed, 1.25);
    }
}
