//! Synthesis: one call per sentence, normalized to the wire rate.

use super::{Tuning, options::Options};
use crate::model::Model;
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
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
    if let Some((engine, secret)) = model.voicevox() {
        let style = if voice.trim().is_empty() {
            &model.selection.model
        } else {
            &voice
        };
        return tokio::select! {
            () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
            result = engine.synthesize(&model.connection, text, style, tuning, secret) => result,
        };
    }
    if let Some(plugin) = model.plugin() {
        let (reply, events, services) = plugin
            .invoke(
                ene_plugin::Operation::Synthesize {
                    request: ene_plugin::SynthesisRequest {
                        endpoint: model.connection.endpoint.clone(),
                        options: plugin.options.clone(),
                        model: model.selection.model.clone(),
                        text: text.into(),
                        voice,
                        speed: tuning.speed(),
                        format: ene_plugin::AudioFormat::Pcm16,
                    },
                },
                cancel,
            )
            .await?;
        return plugin_audio(reply, events, services.as_ref()).await;
    }
    if let Some(provider) = model.gemini() {
        let voice = if voice.trim().is_empty() {
            "Kore"
        } else {
            voice.trim()
        };
        let request = AudioGenerationRequestBuilder::new(text, voice).build();
        let response = tokio::select! {
            () = cancel.cancelled() => return Err(crate::error::denied("speech cancelled")),
            result = provider.audio_generation(&model.selection.model).call(request) => result.map_err(crate::model::provider_error)?,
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
        .map_err(|_| anyhow::anyhow!("audio decoding task failed"))?
}

/// Decodes a base64 audio chunk off the async runtime; a plugin clip can reach
/// twelve megabytes, and that work would otherwise stall every other speech and
/// transcription task on the worker.
async fn decode_base64(data: impl AsRef<[u8]> + Send + 'static) -> Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || STANDARD.decode(&data))
        .await
        .map_err(|_| anyhow::anyhow!("audio decoding task failed"))?
        .map_err(Into::into)
}

const MAX_PLUGIN_AUDIO: usize = 12 * 1024 * 1024;

async fn plugin_audio(
    reply: serde_json::Value,
    events: Vec<ene_plugin::Event>,
    services: &crate::plugins::provider::ProviderServices,
) -> Result<(Vec<u8>, u32)> {
    if events.is_empty() {
        let audio: ene_plugin::SynthesisResult = serde_json::from_value(reply)?;
        ensure!(
            audio.bytes <= MAX_PLUGIN_AUDIO as u64 && (8000..=192_000).contains(&audio.sample_rate),
            "invalid plugin audio handle"
        );
        let mut data = Vec::new();
        loop {
            let chunk = services.read_audio(&audio.handle).await?;
            ensure!(
                (200..300).contains(&chunk.status),
                "plugin audio request failed"
            );
            data.extend(decode_base64(chunk.data_base64).await?);
            ensure!(
                data.len() as u64 <= audio.bytes,
                "plugin exceeded declared audio size"
            );
            if chunk.done {
                break;
            }
        }
        ensure!(data.len() as u64 == audio.bytes, "incomplete plugin audio");
        if audio.format == ene_plugin::AudioFormat::Wav {
            return decode_wav_async(data).await;
        }
        ensure!(data.len().is_multiple_of(2), "invalid PCM audio length");
        return Ok((data, audio.sample_rate));
    }
    let mut rate = 0;
    let mut pcm = Vec::new();
    let mut finished = false;
    for event in events {
        if let ene_plugin::Event::Audio {
            data_base64,
            sample_rate,
            done,
        } = event
        {
            ensure!(
                !finished && (sample_rate == 0 || rate == 0 || sample_rate == rate),
                "invalid plugin audio sequence"
            );
            if sample_rate > 0 {
                rate = sample_rate;
            }
            pcm.extend(decode_base64(data_base64).await?);
            ensure!(
                pcm.len() <= MAX_PLUGIN_AUDIO,
                "plugin returned too much audio"
            );
            finished = done;
        }
    }
    ensure!(
        finished && pcm.len().is_multiple_of(2) && (8000..=192_000).contains(&rate),
        "plugin did not return complete PCM audio"
    );
    Ok((pcm, rate))
}

/// OpenAI-compatible speech, including the Sakura AI Engine's `/audio/speech`.
async fn openai_speech(
    model: &Model,
    text: &str,
    voice: String,
    tuning: &Tuning,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, u32)> {
    let options = Options::parse(&model.connection)?;
    let sakura = crate::model::is_sakura(&model.connection) || options.is_sakura_voicevox();
    let fallback = if sakura { "normal" } else { "alloy" };
    let voice = if voice.trim().is_empty() {
        fallback
    } else {
        voice.trim()
    };
    let (name, voice) = if sakura {
        voice
            .split_once('/')
            .unwrap_or((&model.selection.model, voice))
    } else {
        (&*model.selection.model, voice)
    };
    let mut extra = json!({"response_format": if sakura { "wav" } else { "pcm" }});
    if !tuning.style().is_empty() {
        // The engines that accept a prose style read it as delivery instructions.
        extra["instructions"] = json!(tuning.style());
    }
    let mut request = AudioGenerationRequestBuilder::new(text, voice).additional_params(extra);
    if !sakura {
        request = request.speed(tuning.speed());
    }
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
        assert_eq!(tuning.speed(), 1.0);
        let tuning = Tuning::default().with_speed(1.25);
        assert_eq!(tuning.speed(), 1.25);
    }
}
