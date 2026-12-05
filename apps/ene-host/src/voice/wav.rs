//! WAV framing for the speech engines, which send and receive 16-bit mono PCM.

use anyhow::{Context as _, Result, ensure};

const SAMPLE_BYTES: usize = size_of::<i16>();

/// Frames 16-bit mono PCM as a WAV the speech engines accept.
pub fn encode_wav(rate: u32, pcm: &[u8]) -> Result<Vec<u8>> {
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
    for sample in pcm.as_chunks::<SAMPLE_BYTES>().0 {
        writer.write_sample(i16::from_le_bytes(*sample))?;
    }
    writer.finalize()?;
    Ok(data)
}

/// Reads mono 16-bit PCM and its rate out of a WAV.
pub fn decode_wav(bytes: &[u8]) -> Result<(Vec<u8>, u32)> {
    let reader = wav_codec::WavReader::new(bytes)?;
    let spec = reader.spec();
    ensure!(
        spec.sample_format == wav_codec::SampleFormat::Int
            && spec.bits_per_sample == 16
            && reader.spec_ex().bytes_per_sample == 2
            && spec.channels == 1
            && (8_000..=192_000).contains(&spec.sample_rate),
        "invalid mono PCM WAV format"
    );
    let length = reader.len() as usize * SAMPLE_BYTES;
    let pcm = reader
        .into_inner()
        .get(..length)
        .context("truncated WAV data")?;
    Ok((pcm.to_vec(), spec.sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_framing_round_trips_through_the_decoder() {
        let pcm: Vec<u8> = (0..32u8).collect();
        let mut framed = encode_wav(24_000, &pcm).unwrap();
        assert_eq!(&framed[0..4], b"RIFF");
        assert_eq!(&framed[8..12], b"WAVE");
        assert_eq!(framed.len(), 44 + pcm.len());
        assert_eq!(&framed[44..], &pcm[..]);
        assert!(decode_wav(&framed[..framed.len() - 1]).is_err());
        framed.extend_from_slice(b"LIST");
        assert_eq!(decode_wav(&framed).unwrap(), (pcm, 24_000));
        assert!(encode_wav(0, &[]).is_err());
    }
}
