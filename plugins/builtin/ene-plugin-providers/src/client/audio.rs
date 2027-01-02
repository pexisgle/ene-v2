//! The speech-to-text and text-to-speech calls, and the WAV / PCM framing
//! their answers travel in.

use crate::adapters::Family;
use anyhow::{Result, anyhow};
use ene_domain::types::Modality;
use ene_plugin_abi::model::{
    Bytes, ProviderError, ProviderErrorKind, SttMeta, SttResponse, TtsRequest, TtsResponse,
};
use rig_core::audio_generation::AudioGenerationRequestBuilder;
use rig_core::providers::registry::ProviderConfig;
use serde_json::Value;

use super::Connection;
use super::http::{endpoint_url, post_json, read_bytes, read_json, send};

const DEFAULT_VOICE: &str = "alloy";
const GEMINI_VOICE: &str = "Kore";
const DEFAULT_SPEAKER: &str = "3";
/// The rate raw PCM answers are read at when they carry no WAV header.
const RAW_PCM_RATE: u32 = 24_000;

/// One speech-to-text call over 16 kHz mono PCM. `require` has already
/// refused every adapter that does not serve it, and the ones that do all
/// transcribe the same way. The PCM arrives read off its own binary channel.
pub(crate) async fn stt(
    conn: &Connection,
    meta: &SttMeta,
    pcm_s16le: &[u8],
) -> Result<SttResponse, ProviderError> {
    conn.require(Modality::Stt, "speech to text")?;
    transcribe(conn, meta, pcm_s16le).await
}

/// Posts one recording as a WAV multipart form and reads the transcript.
async fn transcribe(
    conn: &Connection,
    meta: &SttMeta,
    pcm_s16le: &[u8],
) -> Result<SttResponse, ProviderError> {
    let wav = encode_wav(meta.sample_rate, pcm_s16le)?;
    let mut form = reqwest::multipart::Form::new()
        .text("model", meta.model.clone())
        .text("response_format", "json")
        .part(
            "file",
            reqwest::multipart::Part::bytes(wav)
                .file_name("input.wav")
                .mime_str("audio/wav")
                .map_err(|_| anyhow!("the WAV media type could not be built"))?,
        );
    if let Some(language) = &meta.language {
        form = form.text("language", language.clone());
    }
    let url = format!("{}{}", conn.base, conn.transcribe_path);
    let response = send(conn, conn.http.post(url).multipart(form)).await?;
    let json = read_json(response).await?;
    let text = json
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    Ok(SttResponse {
        text,
        duration_seconds: if meta.sample_rate == 0 {
            0.0
        } else {
            (pcm_s16le.len() / 2) as f64 / f64::from(meta.sample_rate)
        },
    })
}

/// One text-to-speech call, answering mono PCM.
pub(crate) async fn tts(
    conn: &Connection,
    request: TtsRequest,
) -> Result<TtsResponse, ProviderError> {
    conn.require(Modality::Tts, "speech synthesis")?;
    // `require` has already refused every other family, so what remains is
    // Gemini, VOICEVOX and the OpenAI-shaped servers.
    let (pcm, sample_rate) = match conn.spec.family {
        Family::Gemini => gemini_speech(conn, &request).await?,
        Family::Voicevox => voicevox_speech(conn, &request).await?,
        _ => openai_speech(conn, &request).await?,
    };
    Ok(TtsResponse {
        pcm_s16le: Bytes::from(pcm),
        sample_rate,
        characters: request.text.chars().count() as u64,
    })
}

/// One speech call on an OpenAI-shaped server, answered as raw PCM or WAV.
async fn openai_speech(
    conn: &Connection,
    request: &TtsRequest,
) -> Result<(Vec<u8>, u32), ProviderError> {
    let body = serde_json::json!({
        "model": request.model,
        "input": request.text,
        "voice": voice_setting(request, "voice").as_deref().unwrap_or(DEFAULT_VOICE),
        "response_format": "pcm",
    });
    let url = format!("{}/audio/speech", conn.base);
    let bytes = audio_body(conn, post_json(conn, url, &body)?).await?;
    Ok(pcm_of(&bytes))
}

/// One speech call on Gemini, which answers a whole clip as a WAV.
async fn gemini_speech(
    conn: &Connection,
    request: &TtsRequest,
) -> Result<(Vec<u8>, u32), ProviderError> {
    let ProviderConfig::Gemini(config) = conn.rig_config()? else {
        return Err(anyhow!("the adapter speaks no Gemini API").into());
    };
    let voice = voice_setting(request, "voice");
    let voice = voice.as_deref().unwrap_or(GEMINI_VOICE).to_owned();
    let speech = config
        .clone()
        .connect(conn.rig.clone())
        .audio_generation(&request.model);
    let call = AudioGenerationRequestBuilder::new(request.text.clone(), voice).build();
    let response = speech
        .call(call)
        .await
        .map_err(|error| conn.rig_failure(&error))?;
    Ok(pcm_of(&response.audio))
}

/// One speech call on a VOICEVOX-compatible engine: an audio query, then
/// the synthesis that answers it as a WAV.
async fn voicevox_speech(
    conn: &Connection,
    request: &TtsRequest,
) -> Result<(Vec<u8>, u32), ProviderError> {
    let speaker = voice_setting(request, "speaker");
    let speaker = speaker.as_deref().unwrap_or(DEFAULT_SPEAKER).to_owned();
    let query_url = endpoint_url(
        &conn.base,
        "/audio_query",
        &[
            ("speaker", speaker.as_str()),
            ("text", request.text.as_str()),
        ],
    )?;
    let query = read_json(send(conn, conn.http.post(query_url)).await?).await?;
    let synthesis_url = endpoint_url(&conn.base, "/synthesis", &[("speaker", speaker.as_str())])?;
    let bytes = audio_body(conn, post_json(conn, synthesis_url, &query)?).await?;
    strip_wav(&bytes).ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::Other,
            "the speech engine did not answer a WAV",
        )
    })
}

async fn audio_body(
    conn: &Connection,
    request: reqwest::RequestBuilder,
) -> Result<Vec<u8>, ProviderError> {
    read_bytes(send(conn, request).await?).await
}

fn voice_setting(request: &TtsRequest, key: &str) -> Option<String> {
    let value = request.voice_settings.get(key)?;
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_u64().map(|number| number.to_string()))
}

/// Frames 16-bit mono PCM as a WAV the speech engines accept.
fn encode_wav(rate: u32, pcm: &[u8]) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    // The writer targets memory, so a failure here means the framing itself
    // broke, not the transport.
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)
            .map_err(|error| anyhow!("the WAV header could not be written: {error}"))?;
        for chunk in pcm.as_chunks::<2>().0 {
            writer
                .write_sample(i16::from_le_bytes(*chunk))
                .map_err(|error| anyhow!("the WAV samples could not be written: {error}"))?;
        }
        writer
            .finalize()
            .map_err(|error| anyhow!("the WAV could not be finalized: {error}"))?;
    }
    Ok(cursor.into_inner())
}

/// The samples of a WAV answer and the rate its `fmt ` chunk names, or
/// `None` when the answer is not a 16-bit integer WAV.
fn strip_wav(bytes: &[u8]) -> Option<(Vec<u8>, u32)> {
    let mut reader = hound::WavReader::new(std::io::Cursor::new(bytes)).ok()?;
    let spec = reader.spec();
    if spec.sample_format != hound::SampleFormat::Int || spec.bits_per_sample != 16 {
        return None;
    }
    let mut pcm = Vec::new();
    for sample in reader.samples::<i16>() {
        pcm.extend_from_slice(&sample.ok()?.to_le_bytes());
    }
    Some((pcm, spec.sample_rate))
}

/// The samples an answer carries: a WAV's own, or raw PCM at the wire rate.
fn pcm_of(bytes: &[u8]) -> (Vec<u8>, u32) {
    strip_wav(bytes).unwrap_or_else(|| (bytes.to_vec(), RAW_PCM_RATE))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    #[test]
    fn a_wav_round_trip_preserves_the_samples_at_any_rate() {
        let pcm = pcm_bytes(&[0, 1, -1, 32_767, -32_768, 12_345]);
        for rate in [8_000, 16_000, 24_000, 44_100, 48_000] {
            let wav = encode_wav(rate, &pcm).expect("the WAV is written to memory");
            let (stripped, stripped_rate) = strip_wav(&wav).expect("the WAV reads back");
            assert_eq!(stripped_rate, rate, "rate {rate}");
            assert_eq!(stripped, pcm, "rate {rate}");
        }
    }

    #[test]
    fn an_empty_recording_still_round_trips() {
        let wav = encode_wav(16_000, &[]).expect("the WAV is written to memory");
        let (stripped, rate) = strip_wav(&wav).expect("the WAV reads back");
        assert_eq!(rate, 16_000);
        assert_eq!(stripped, [] as [u8; 0]);
    }

    #[test]
    fn a_wav_that_is_not_16_bit_integer_pcm_is_refused() {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 24_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("the header");
            writer.write_sample(0.5f32).expect("the sample");
            writer.finalize().expect("the finalize");
        }
        assert!(strip_wav(&cursor.into_inner()).is_none());
    }

    #[test]
    fn non_wav_bytes_fall_back_to_raw_pcm_at_the_wire_rate() {
        let bytes = b"not a wav at all";
        assert!(strip_wav(bytes).is_none());
        let (pcm, rate) = pcm_of(bytes);
        assert_eq!(pcm, bytes);
        assert_eq!(rate, RAW_PCM_RATE);
    }
}
