//! PCM conversion for the voice pipeline: `rubato` FFT resampling and WAV framing.
//!
//! Engines answer at their own rate, so every synthesized clip is normalized to
//! [`ene_rpc::pcm::WIRE_RATE`] with the same FFT filter, and capture is converted to
//! [`TRANSCRIPTION_RATE`] before it becomes a WAV. Linear interpolation was
//! audibly rough at these ratios; the FFT filter keeps the formants intact.

use anyhow::{Context, Result, ensure};
use rubato::{Resampler as _, audioadapter_buffers::direct::InterleavedSlice};

use ene_rpc::pcm::{SAMPLE_BYTES, decode, encode};

/// The rate transcription engines expect.
pub(crate) const TRANSCRIPTION_RATE: u32 = 16_000;

/// One conversion request for a finite clip: large enough for the FFT filter to
/// be efficient, small enough that a long utterance stays cheap.
const CLIP_CHUNK: usize = 1_024;

/// Converts 16-bit mono PCM between two rates, preserving the clip length.
pub(crate) fn resample_pcm16_mono(pcm: &[u8], from: u32, to: u32) -> Result<Vec<u8>> {
    ensure!(
        pcm.len().is_multiple_of(SAMPLE_BYTES),
        "the audio has an odd number of PCM bytes"
    );
    ensure!(from > 0 && to > 0, "the audio has no sample rate");
    if from == to || pcm.is_empty() {
        return Ok(pcm.to_vec());
    }
    let samples = decode(pcm);
    let expected = ((samples.len() as f64) * f64::from(to) / f64::from(from)).round() as usize;
    let mut converted = convert(from, to, &samples)?;
    converted.truncate(expected);
    Ok(encode(&converted))
}

/// Converts one clip, trimming the filter delay and the padded tail.
fn convert(from: u32, to: u32, samples: &[f32]) -> Result<Vec<f32>> {
    let mut inner = rubato::Fft::<f32>::new(
        from as usize,
        to as usize,
        CLIP_CHUNK,
        1,
        rubato::FixedSync::Input,
    )
    .with_context(|| format!("the sample rate {from} Hz cannot be converted to {to} Hz"))?;
    let input = InterleavedSlice::new(samples, 1, samples.len())
        .context("the clip does not fit the resampler")?;
    let output = inner
        .process_all(&input, samples.len(), None)
        .map_err(|error| anyhow::anyhow!("the audio was not converted: {error}"))?;
    Ok(output.take_data())
}

/// Frames 16-bit mono PCM as a WAV the transcription engines accept.
pub(crate) fn wav(rate: u32, pcm: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (8_000..=192_000).contains(&rate),
        "the audio sample rate cannot be written to a WAV"
    );
    ensure!(
        pcm.len().is_multiple_of(SAMPLE_BYTES),
        "the audio has an odd number of PCM bytes"
    );
    ensure!(
        pcm.len() <= (u32::MAX - 36) as usize,
        "the audio is too large for a WAV"
    );
    let mut data = Vec::with_capacity(44 + pcm.len());
    let spec = wav_codec::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: wav_codec::SampleFormat::Int,
    };
    let mut writer = wav_codec::WavWriter::new(std::io::Cursor::new(&mut data), spec)?;
    for sample in pcm.as_chunks::<2>().0 {
        writer.write_sample(i16::from_le_bytes(*sample))?;
    }
    writer.finalize()?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_rpc::pcm::WIRE_RATE;

    fn pcm_bytes(len: usize) -> Vec<u8> {
        (0..len)
            .flat_map(|index| (index as i16).wrapping_mul(151).to_le_bytes())
            .collect()
    }

    #[test]
    fn resampling_24khz_to_48khz_preserves_the_length_and_stays_finite() {
        let pcm = pcm_bytes(2_400);
        let up = resample_pcm16_mono(&pcm, WIRE_RATE, 48_000).unwrap();
        assert_eq!(up.len(), 4_800 * 2);
        let audible = up.as_chunks::<2>().0;
        assert!(audible.iter().any(|pair| i16::from_le_bytes(*pair) != 0));
    }

    #[test]
    fn resampling_48khz_to_16khz_preserves_the_length_and_stays_finite() {
        let pcm = pcm_bytes(4_800);
        let down = resample_pcm16_mono(&pcm, 48_000, TRANSCRIPTION_RATE).unwrap();
        assert_eq!(down.len(), 1_600 * 2);
        let audible = down
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|pair| i16::from_le_bytes(**pair) != 0)
            .count();
        assert!(audible > 0, "a converted clip keeps its signal");
    }

    #[test]
    fn identity_and_empty_clips_round_trip_untouched() {
        let pcm = pcm_bytes(64);
        assert_eq!(
            resample_pcm16_mono(&pcm, WIRE_RATE, WIRE_RATE).unwrap(),
            pcm
        );
        assert_eq!(
            resample_pcm16_mono(&[], 48_000, WIRE_RATE).unwrap(),
            [] as [u8; 0]
        );
        assert!(resample_pcm16_mono(&[0], 48_000, WIRE_RATE).is_err());
        assert!(resample_pcm16_mono(&[0, 0], 0, WIRE_RATE).is_err());
    }

    #[test]
    fn wav_framing_declares_the_pcm_length() {
        let pcm = pcm_bytes(32);
        let mut framed = wav(WIRE_RATE, &pcm).unwrap();
        assert_eq!(&framed[0..4], b"RIFF");
        assert_eq!(&framed[8..12], b"WAVE");
        assert_eq!(framed.len(), 44 + pcm.len());
        assert_eq!(&framed[44..], &pcm[..]);
        assert!(crate::voicevox::decode_wav(&framed[..framed.len() - 1]).is_err());
        framed.extend_from_slice(b"LIST");
        assert_eq!(
            crate::voicevox::decode_wav(&framed).unwrap(),
            (pcm, WIRE_RATE)
        );
        assert!(wav(0, &[]).is_err());
    }
}
