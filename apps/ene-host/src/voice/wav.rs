//! WAV framing for the speech engines, which send and receive 16-bit mono PCM.

use anyhow::{Context as _, Result, ensure};

const SAMPLE_BYTES: usize = size_of::<i16>();

/// The channels a speech engine's WAV carries.
const CHANNELS: u16 = 1;
/// The bits one sample of it holds.
const BITS: u16 = 16;
/// The bytes one sample of every channel takes.
const BLOCK_ALIGN: u16 = CHANNELS * BITS / 8;
/// The sample rates a speech engine's WAV may use.
const MIN_RATE: u32 = 8_000;
const MAX_RATE: u32 = 192_000;

/// The bytes that precede the samples: the RIFF header, the `fmt ` chunk and
/// the `data` chunk's own header.
const HEADER_BYTES: usize = 44;
/// The RIFF size field counts everything after itself.
const CHUNK_TAIL: usize = HEADER_BYTES - 8;

/// Frames 16-bit mono PCM as a WAV the speech engines accept.
pub fn encode_wav(rate: u32, pcm: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        (MIN_RATE..=MAX_RATE).contains(&rate),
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
    let mut wav = Vec::with_capacity(HEADER_BYTES + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((pcm.len() + CHUNK_TAIL) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * u32::from(BLOCK_ALIGN)).to_le_bytes());
    wav.extend_from_slice(&BLOCK_ALIGN.to_le_bytes());
    wav.extend_from_slice(&BITS.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(pcm);
    Ok(wav)
}

/// Where a streamed WAV's samples begin, and the rate they are at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WavHeader {
    pub sample_rate: u32,
    pub data_offset: usize,
}

/// Takes the whole samples out of `buffer`, leaving a trailing odd byte for the
/// chunk it belongs to.
pub(crate) fn take_aligned(buffer: &mut Vec<u8>) -> Vec<u8> {
    let aligned = buffer.len() & !1;
    let tail = buffer.split_off(aligned);
    std::mem::replace(buffer, tail)
}

/// Parses a 16-bit mono PCM WAV header from a partial stream buffer.
/// Returns `Ok(None)` when more bytes are needed, `Ok(Some(header))` once the
/// `data` chunk starts, or `Err` on an unsupported/invalid WAV format.
pub(crate) fn parse_wav_header(bytes: &[u8]) -> Result<Option<WavHeader>> {
    // The RIFF tag and the size field, then the WAVE tag.
    const PREFIX: usize = 12;
    // A chunk's tag and size field.
    const CHUNK_HEADER: usize = 8;
    if bytes.len() < PREFIX {
        return Ok(None);
    }
    ensure!(bytes.starts_with(b"RIFF"), "the audio is not a RIFF file");
    ensure!(&bytes[8..PREFIX] == b"WAVE", "the audio is not a WAVE file");
    let mut sample_rate = None;
    let mut offset = PREFIX;
    loop {
        let Some(chunk) = bytes.get(offset..offset + CHUNK_HEADER) else {
            return Ok(None);
        };
        let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as usize;
        let body = offset + CHUNK_HEADER;
        if &chunk[0..4] == b"data" {
            let rate = sample_rate.context("the WAV has no format chunk")?;
            return Ok(Some(WavHeader {
                sample_rate: rate,
                data_offset: body,
            }));
        }
        // Engines put a `LIST`, `JUNK` or `fact` chunk before the samples;
        // skipping one needs all of it.
        let end = body
            .checked_add(size)
            .context("the WAV chunk is too large")?;
        let Some(body) = bytes.get(body..end) else {
            return Ok(None);
        };
        if &chunk[0..4] == b"fmt " {
            sample_rate = Some(format_rate(body)?);
        }
        // A chunk body is word-aligned: an odd one is padded.
        offset = end + (size & 1);
    }
}

/// The sample rate of a `fmt ` chunk, refusing anything but 16-bit mono PCM.
fn format_rate(chunk: &[u8]) -> Result<u32> {
    // The bytes of a `fmt ` chunk that describe PCM.
    const PCM_FIELDS: usize = 16;
    ensure!(
        chunk.len() >= PCM_FIELDS,
        "the WAV format chunk is too short"
    );
    let audio_format = u16::from_le_bytes([chunk[0], chunk[1]]);
    let channels = u16::from_le_bytes([chunk[2], chunk[3]]);
    let rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
    let bits = u16::from_le_bytes([chunk[14], chunk[15]]);
    ensure!(
        audio_format == 1
            && channels == CHANNELS
            && bits == BITS
            && (MIN_RATE..=MAX_RATE).contains(&rate),
        "invalid mono PCM WAV format"
    );
    Ok(rate)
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
            && (MIN_RATE..=MAX_RATE).contains(&spec.sample_rate),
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
        assert!(encode_wav(24_000, &[0]).is_err());
        assert!(encode_wav(200_000, &[]).is_err());
    }

    #[test]
    fn the_header_names_sixteen_bit_mono_pcm() {
        let framed = encode_wav(24_000, &[0; 4]).unwrap();
        let mut expected = Vec::new();
        expected.extend_from_slice(b"RIFF");
        expected.extend_from_slice(&40u32.to_le_bytes());
        expected.extend_from_slice(b"WAVEfmt ");
        expected.extend_from_slice(&16u32.to_le_bytes());
        expected.extend_from_slice(&1u16.to_le_bytes());
        expected.extend_from_slice(&1u16.to_le_bytes());
        expected.extend_from_slice(&24_000u32.to_le_bytes());
        expected.extend_from_slice(&48_000u32.to_le_bytes());
        expected.extend_from_slice(&2u16.to_le_bytes());
        expected.extend_from_slice(&16u16.to_le_bytes());
        expected.extend_from_slice(b"data");
        expected.extend_from_slice(&4u32.to_le_bytes());
        assert_eq!(framed[..44], expected[..]);
        assert_eq!(&framed[44..], [0, 0, 0, 0]);
    }

    /// One RIFF chunk with `id`, padded to a word boundary.
    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(id);
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(body);
        if !body.len().is_multiple_of(2) {
            bytes.push(0);
        }
        bytes
    }

    /// A 16-bit mono PCM WAV at `rate`, with `before` chunks between its
    /// format chunk and its samples.
    fn wave(rate: u32, before: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&CHANNELS.to_le_bytes());
        body.extend_from_slice(&rate.to_le_bytes());
        body.extend_from_slice(&(rate * u32::from(BLOCK_ALIGN)).to_le_bytes());
        body.extend_from_slice(&BLOCK_ALIGN.to_le_bytes());
        body.extend_from_slice(&BITS.to_le_bytes());
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(&chunk(b"fmt ", &body));
        for extra in before {
            bytes.extend_from_slice(extra);
        }
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes
    }

    #[test]
    fn a_standard_header_names_the_rate_and_where_the_samples_begin() {
        let wav = wave(24_000, &[]);
        assert_eq!(
            parse_wav_header(&wav).unwrap(),
            Some(WavHeader {
                sample_rate: 24_000,
                data_offset: 44,
            })
        );
        // A stream may arrive one byte at a time.
        for length in 0..44 {
            assert_eq!(parse_wav_header(&wav[..length]).unwrap(), None, "{length}");
        }
        // The samples themselves are the caller's to align.
        assert_eq!(
            parse_wav_header(&wav[..45]).unwrap(),
            parse_wav_header(&wav).unwrap()
        );
    }

    #[test]
    fn chunks_before_the_samples_are_skipped() {
        let wav = wave(
            16_000,
            &[
                chunk(b"JUNK", &[7; 13]),
                chunk(b"LIST", b"INFOene"),
                chunk(b"fact", &4u32.to_le_bytes()),
            ],
        );
        assert_eq!(
            parse_wav_header(&wav).unwrap(),
            Some(WavHeader {
                sample_rate: 16_000,
                data_offset: 94,
            })
        );
        // A skipped chunk that has not fully arrived yet is waited for.
        for length in 0..94 {
            assert_eq!(parse_wav_header(&wav[..length]).unwrap(), None, "{length}");
        }
    }

    #[test]
    fn an_unsupported_wav_format_is_refused() {
        let mut stereo = wave(24_000, &[]);
        stereo[22..24].copy_from_slice(&2u16.to_le_bytes());
        assert!(parse_wav_header(&stereo).is_err());
        let mut float = wave(24_000, &[]);
        float[20..22].copy_from_slice(&3u16.to_le_bytes());
        assert!(parse_wav_header(&float).is_err());
        let mut eight_bit = wave(24_000, &[]);
        eight_bit[34..36].copy_from_slice(&8u16.to_le_bytes());
        assert!(parse_wav_header(&eight_bit).is_err());
        assert!(parse_wav_header(&wave(4_000, &[])).is_err());
        // A truncated `fmt ` chunk cannot describe anything.
        let mut short = wave(24_000, &[]);
        short[16..20].copy_from_slice(&8u32.to_le_bytes());
        assert!(parse_wav_header(&short).is_err());
        assert!(parse_wav_header(b"not a wave file at all").is_err());
    }

    #[test]
    fn samples_without_a_format_chunk_are_refused() {
        let mut bytes = Vec::from(*b"RIFF");
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        assert!(parse_wav_header(&bytes).is_err());
    }
}
