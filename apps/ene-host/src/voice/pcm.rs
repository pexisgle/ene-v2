//! PCM conversion for the voice pipeline: `rubato` FFT resampling and WAV framing.
//!
//! Engines answer at their own rate, so every synthesized clip is normalized to
//! [`WIRE_RATE`] with the same FFT filter, and capture is converted to
//! [`TRANSCRIPTION_RATE`] before it becomes a WAV. Linear interpolation was
//! audibly rough at these ratios; the FFT filter keeps the formants intact.

use anyhow::{Context, Result, ensure};
use rubato::{Resampler as _, audioadapter_buffers::direct::InterleavedSlice};

/// The rate the host and the desktop agree on for synthesized speech.
pub(crate) const WIRE_RATE: u32 = 24_000;

/// The rate transcription engines expect.
pub(crate) const TRANSCRIPTION_RATE: u32 = 16_000;

/// One conversion request for a finite clip: large enough for the FFT filter to
/// be efficient, small enough that a long utterance stays cheap.
const CLIP_CHUNK: usize = 1_024;

/// Converts 16-bit mono PCM between two rates, preserving the clip length.
pub(crate) fn resample_pcm16_mono(pcm: &[u8], from: u32, to: u32) -> Result<Vec<u8>> {
    ensure!(
        pcm.len().is_multiple_of(2),
        "the audio has an odd number of PCM bytes"
    );
    ensure!(from > 0 && to > 0, "the audio has no sample rate");
    if from == to || pcm.is_empty() {
        return Ok(pcm.to_vec());
    }
    let samples: Vec<f32> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0)
        .collect();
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

/// Encodes samples as 16-bit little-endian mono PCM, clamping out of range values.
pub(crate) fn encode(samples: &[f32]) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        let value = if sample.is_finite() {
            (sample.clamp(-1., 1.) * 32_767.).round() as i16
        } else {
            0
        };
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    pcm
}

/// Frames 16-bit mono PCM as a WAV the transcription engines accept.
pub(crate) fn wav(rate: u32, pcm: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (8_000..=192_000).contains(&rate),
        "the audio sample rate cannot be written to a WAV"
    );
    ensure!(
        pcm.len().is_multiple_of(2),
        "the audio has an odd number of PCM bytes"
    );
    let size = u32::try_from(pcm.len()).context("the audio is too large for a WAV")?;
    let mut data = Vec::with_capacity(44 + pcm.len());
    data.extend(b"RIFF");
    data.extend((36 + size).to_le_bytes());
    data.extend(b"WAVEfmt ");
    data.extend(16u32.to_le_bytes());
    data.extend([1, 0, 1, 0]);
    data.extend(rate.to_le_bytes());
    data.extend(rate.saturating_mul(2).to_le_bytes());
    data.extend([2, 0, 16, 0]);
    data.extend(b"data");
    data.extend(size.to_le_bytes());
    data.extend(pcm);
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let framed = wav(WIRE_RATE, &pcm).unwrap();
        assert_eq!(&framed[0..4], b"RIFF");
        assert_eq!(&framed[8..12], b"WAVE");
        assert_eq!(framed.len(), 44 + pcm.len());
        assert_eq!(&framed[44..], &pcm[..]);
        assert!(wav(0, &pcm).is_err());
    }
}
