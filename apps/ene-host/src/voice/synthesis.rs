//! Synthesis: one call per sentence, normalized to the wire rate.

use super::{Tuning, options::Options};
use crate::model::Model;
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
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
            clip.len() + pcm.len() <= MAX_PLUGIN_AUDIO,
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
        if let Some(plugin) = model.plugin() {
            let mut request = ene_plugin::SynthesisRequest {
                endpoint: plugin.endpoint().to_owned(),
                options: plugin.options.clone(),
                model: model.selection.model.clone(),
                text: text.to_owned(), voice, speed: tuning.speed(),
                format: ene_plugin::AudioFormat::Pcm16,
            };
            request.set_voice_tuning(tuning.pitch(), tuning.style());
            let (send, mut events) = tokio::sync::mpsc::channel(8);
            let operation = ene_plugin::Operation::Synthesize { request };
            let call = plugin.invoke_events(operation, cancel, send);
            tokio::pin!(call);
            let mut result = None;
            let mut audio = PcmEvents::default();
            loop {
                let event = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
                    event = events.recv() => Ok(event),
                    reply = &mut call, if result.is_none() => {
                        // The guest can finish while it still has audio in the channel.
                        result = Some(reply);
                        continue;
                    }
                }?;
                let Some(event) = event else { break };
                if let Some(chunk) = audio.push(event)? {
                    yield chunk;
                }
            }
            let (reply, services) = match result {
                Some(reply) => reply?,
                None => call.await?,
            };
            if audio.count == 0 {
                yield audio_handle(reply, services.as_ref()).await?;
            } else {
                audio.finish()?;
            }
        } else {
            yield buffered(model, text, voice, tuning, cancel).await?;
        }
    }
}

async fn buffered(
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

async fn audio_handle(
    reply: serde_json::Value,
    services: &crate::plugins::provider::ProviderServices,
) -> Result<(Vec<u8>, u32)> {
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
    Ok((data, audio.sample_rate))
}

#[derive(Default)]
struct PcmEvents {
    count: usize,
    bytes: usize,
    rate: u32,
    done: bool,
    pending: Vec<u8>,
}

impl PcmEvents {
    fn push(&mut self, event: ene_plugin::Event) -> Result<Option<(Vec<u8>, u32)>> {
        let ene_plugin::Event::Audio {
            data_base64,
            sample_rate,
            done,
        } = event
        else {
            anyhow::bail!("unexpected speech event");
        };
        ensure!(
            !self.done
                && (sample_rate == 0
                    || ((8_000..=192_000).contains(&sample_rate)
                        && (self.rate == 0 || self.rate == sample_rate))),
            "invalid plugin audio sequence"
        );
        if sample_rate != 0 {
            self.rate = sample_rate;
        }
        let bytes = STANDARD.decode(data_base64)?;
        self.bytes += bytes.len();
        ensure!(
            self.bytes <= MAX_PLUGIN_AUDIO,
            "plugin returned too much audio"
        );
        self.pending.extend(bytes);
        self.count += 1;
        self.done = done;
        if self.rate == 0 || self.pending.len() < 2 {
            return Ok(None);
        }
        let mut pcm = std::mem::take(&mut self.pending);
        if pcm.len() % 2 == 1
            && let Some(last) = pcm.pop()
        {
            self.pending.push(last);
        }
        Ok(Some((pcm, self.rate)))
    }

    fn finish(self) -> Result<()> {
        ensure!(
            self.done && self.pending.is_empty() && self.rate != 0 && self.bytes > 0,
            "plugin did not return complete PCM audio"
        );
        Ok(())
    }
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
