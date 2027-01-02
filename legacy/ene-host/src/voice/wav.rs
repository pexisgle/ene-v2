//! WAV framing for the speech engines, which speak and hear 16-bit mono PCM.
//!
//! An engine answers either a WAV or raw PCM, whole or in pieces that need not
//! end on a sample. One reader turns any of those into whole samples.

use super::WIRE_RATE;
use super::speaker::Pcm;
use anyhow::{Context as _, Result, anyhow, ensure};
use futures_util::{StreamExt as _, stream::BoxStream};
use rig_core::http_client::StreamingResponse;

const SAMPLE_BYTES: usize = size_of::<i16>();

/// The channels a speech engine's WAV carries.
const CHANNELS: u16 = 1;
/// The bits one sample of it holds.
const BITS: u16 = 16;
/// The bytes one sample of every channel takes.
const BLOCK_ALIGN: u16 = CHANNELS * BITS / 8;

/// The bytes that precede the samples: the RIFF header, the `fmt ` chunk and
/// the `data` chunk's own header.
const HEADER_BYTES: usize = 44;
/// The RIFF size field counts everything after itself.
const CHUNK_TAIL: usize = HEADER_BYTES - 8;

/// Frames 16-bit mono PCM as a WAV the speech engines accept.
pub(crate) fn encode_wav(rate: u32, pcm: &[u8]) -> Vec<u8> {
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
    wav
}

/// Reads the audio a speech engine streams back, as it arrives.
pub(crate) fn stream<'a>(
    answer: impl Future<Output = Result<StreamingResponse>> + Send + 'a,
) -> BoxStream<'a, Result<Pcm>> {
    async_stream::try_stream! {
        let mut body = answer.await?.into_body();
        let mut reader = Reader::default();
        while let Some(piece) = body.next().await {
            let piece = piece.map_err(|_| anyhow!("the speech engine's audio stopped early"))?;
            if let Some(pcm) = reader.push(&piece)? {
                yield pcm;
            }
        }
        reader.finish()?;
    }
    .boxed()
}

/// Reads a whole answer at once.
pub(crate) fn decode_wav(bytes: &[u8]) -> Result<Pcm> {
    let mut reader = Reader::default();
    let clip = reader.push(bytes)?.unwrap_or_default();
    reader.finish()?;
    Ok(clip)
}

/// Reads one engine's answer as 16-bit mono samples at the rate they were
/// recorded at, whatever framing it uses.
///
/// The reader is fed the answer as it arrives and yields whole samples only, so
/// a piece that ends inside one waits for the rest of it.
#[derive(Default)]
pub(crate) struct Reader {
    /// How the samples are framed, once enough of the answer says it.
    framing: Option<Framing>,
    /// Bytes not read yet: the header still arriving, or the rest of a sample.
    buffer: Vec<u8>,
    /// Whether any sample has been read at all.
    heard: bool,
}

/// What an answer's first bytes say about its samples.
struct Framing {
    rate: u32,
    /// How many bytes of samples are still to come, at most.
    left: usize,
}

impl Reader {
    /// Reads bare samples at `rate`, which something beside the audio named.
    pub(crate) fn raw(rate: u32) -> Self {
        let framing = Framing {
            rate,
            left: usize::MAX,
        };
        Self {
            framing: Some(framing),
            ..Self::default()
        }
    }

    /// Reads the next piece of the answer, and answers the whole samples it
    /// completed.
    pub(crate) fn push(&mut self, piece: &[u8]) -> Result<Option<Pcm>> {
        self.buffer.extend_from_slice(piece);
        let framing = match &mut self.framing {
            Some(framing) => framing,
            None => {
                let Some((start, framing)) = framing(&self.buffer)? else {
                    return Ok(None);
                };
                self.buffer.drain(..start);
                self.framing.insert(framing)
            }
        };
        // A chunk that follows the samples is not audio.
        self.buffer.truncate(framing.left);
        let whole = self.buffer.len() / SAMPLE_BYTES * SAMPLE_BYTES;
        if whole == 0 {
            return Ok(None);
        }
        framing.left -= whole;
        self.heard = true;
        Ok(Some(Pcm {
            bytes: self.buffer.drain(..whole).collect(),
            rate: framing.rate,
        }))
    }

    /// Ends the answer, which must have carried whole samples.
    fn finish(self) -> Result<()> {
        ensure!(self.heard, "the audio carries no samples");
        ensure!(self.buffer.is_empty(), "the audio ends inside a sample");
        Ok(())
    }
}

/// Reads how an answer frames its samples and where they begin, or `None`
/// while more of it is still to come.
///
/// A WAV names its rate and its length; anything else is raw PCM at
/// [`WIRE_RATE`], up to the end of the answer.
fn framing(bytes: &[u8]) -> Result<Option<(usize, Framing)>> {
    const TAG: &[u8] = b"RIFF";
    // The RIFF tag and the size field, then the WAVE tag.
    const PREFIX: usize = 12;
    // A chunk's tag and size field.
    const CHUNK_HEADER: usize = 8;
    if !TAG.starts_with(&bytes[..bytes.len().min(TAG.len())]) {
        let raw = Framing {
            rate: WIRE_RATE,
            left: usize::MAX,
        };
        return Ok(Some((0, raw)));
    }
    if bytes.len() < PREFIX {
        return Ok(None);
    }
    ensure!(&bytes[8..PREFIX] == b"WAVE", "the audio is not a WAVE file");
    let mut rate = None;
    let mut offset = PREFIX;
    loop {
        let Some(chunk) = bytes.get(offset..offset + CHUNK_HEADER) else {
            return Ok(None);
        };
        let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]) as usize;
        let start = offset + CHUNK_HEADER;
        if &chunk[..4] == b"data" {
            // A streamed WAV does not know its length yet, and says nothing or
            // everything instead.
            let named = size != 0 && size != u32::MAX as usize;
            let framing = Framing {
                rate: rate.context("the WAV has no format chunk")?,
                left: if named { size } else { usize::MAX },
            };
            return Ok(Some((start, framing)));
        }
        // Engines put a `LIST`, `JUNK` or `fact` chunk before the samples;
        // skipping one needs all of it.
        let Some(body) = bytes.get(start..start + size) else {
            return Ok(None);
        };
        if &chunk[..4] == b"fmt " {
            rate = Some(format_rate(body)?);
        }
        // A chunk body is word-aligned: an odd one is padded.
        offset = start + size + size % 2;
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
        audio_format == 1 && channels == CHANNELS && bits == BITS,
        "the WAV is not 16-bit mono PCM"
    );
    Ok(rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    /// What the reader hears when the answer arrives in `pieces`.
    fn heard<'a>(pieces: impl IntoIterator<Item = &'a [u8]>) -> Result<Pcm> {
        let mut reader = Reader::default();
        let mut heard = Vec::new();
        for piece in pieces {
            heard.extend(reader.push(piece)?);
        }
        reader.finish()?;
        let rate = heard.first().context("nothing was heard")?.rate;
        assert!(heard.iter().all(|pcm| pcm.rate == rate), "{heard:?}");
        let bytes = heard.into_iter().flat_map(|pcm| pcm.bytes).collect();
        Ok(Pcm { bytes, rate })
    }

    #[test]
    fn wav_framing_round_trips_through_the_reader() -> Result<()> {
        let pcm: Vec<u8> = (0..32u8).collect();
        let mut framed = encode_wav(24_000, &pcm);
        assert_eq!(&framed[0..4], b"RIFF");
        assert_eq!(&framed[8..12], b"WAVE");
        assert_eq!(framed.len(), 44 + pcm.len());
        assert_eq!(&framed[44..], &pcm[..]);
        assert_eq!(
            decode_wav(&framed)?,
            Pcm {
                bytes: pcm.clone(),
                rate: 24_000
            }
        );
        // A clip that lost its last byte ends inside a sample.
        assert!(decode_wav(&framed[..framed.len() - 1]).is_err());
        framed.extend_from_slice(b"LIST");
        assert_eq!(decode_wav(&framed)?.bytes, pcm);
        Ok(())
    }

    #[test]
    fn the_header_names_sixteen_bit_mono_pcm() {
        let framed = encode_wav(24_000, &[0; 4]);
        // Written out field by field, so this checks `encode_wav` itself.
        let expected = [
            b"RIFF".as_slice(),
            &40u32.to_le_bytes(),
            b"WAVEfmt ",
            &16u32.to_le_bytes(),
            &1u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &24_000u32.to_le_bytes(),
            &48_000u32.to_le_bytes(),
            &2u16.to_le_bytes(),
            &16u16.to_le_bytes(),
            b"data",
            &4u32.to_le_bytes(),
        ]
        .concat();
        assert_eq!(framed[..44], expected[..]);
        assert_eq!(&framed[44..], [0, 0, 0, 0]);
    }

    /// One RIFF chunk with `id`, padded to a word boundary.
    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32).to_le_bytes();
        let mut bytes = [id.as_slice(), size.as_slice(), body].concat();
        if !body.len().is_multiple_of(2) {
            bytes.push(0);
        }
        bytes
    }

    /// A 16-bit mono PCM WAV at `rate` with four sample bytes, holding `before`
    /// chunks between its format chunk and its samples and `after` ones behind
    /// them. The length in its header is the one without them, which no reader
    /// of a stream can go by.
    fn wave(rate: u32, before: &[Vec<u8>], after: &[Vec<u8>]) -> Vec<u8> {
        let framed = encode_wav(rate, &[0; 4]);
        let (header, data) = framed.split_at(36);
        [
            header,
            before.concat().as_slice(),
            data,
            after.concat().as_slice(),
        ]
        .concat()
    }

    #[test]
    fn chunks_before_the_samples_are_skipped() -> Result<()> {
        let wav = wave(
            16_000,
            &[
                chunk(b"JUNK", &[7; 13]),
                chunk(b"LIST", b"INFOene"),
                chunk(b"fact", &4u32.to_le_bytes()),
            ],
            &[],
        );
        // A skipped chunk that has not fully arrived yet is waited for.
        assert_eq!(
            heard(wav.chunks(1))?,
            Pcm {
                bytes: vec![0, 0, 0, 0],
                rate: 16_000
            }
        );
        Ok(())
    }

    #[test]
    fn a_chunk_behind_the_samples_is_not_audio() -> Result<()> {
        let wav = wave(24_000, &[], &[chunk(b"LIST", b"INFOene")]);
        let expected = Pcm {
            bytes: vec![0, 0, 0, 0],
            rate: 24_000,
        };
        // Every split of the same answer reads the same samples.
        for length in 0..=wav.len() {
            assert_eq!(
                heard([&wav[..length], &wav[length..]])?,
                expected,
                "the split at {length}"
            );
        }
        Ok(())
    }

    #[test]
    fn raw_pcm_is_heard_at_the_wire_rate() -> Result<()> {
        let pcm: Vec<u8> = (0..16u8).collect();
        let expected = Pcm {
            bytes: pcm.clone(),
            rate: WIRE_RATE,
        };
        assert_eq!(decode_wav(&pcm)?, expected);
        // A stream that arrives one byte at a time reads the same samples.
        assert_eq!(heard(pcm.chunks(1))?, expected);
        // Raw PCM that ends inside a sample is refused, and so is an answer
        // with no samples at all.
        assert!(decode_wav(&pcm[..5]).is_err());
        assert!(decode_wav(&[]).is_err());
        Ok(())
    }

    #[test]
    fn an_unsupported_wav_format_is_refused() {
        // Each row spoils one field of a valid file with a little-endian u16.
        let rows: [(usize, u16); 4] = [
            (22, 2), // two channels
            (20, 3), // float samples
            (34, 8), // eight bits
            (16, 8), // a truncated `fmt ` chunk
        ];
        for (offset, value) in rows {
            let mut wav = wave(24_000, &[], &[]);
            wav[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
            assert!(decode_wav(&wav).is_err(), "offset {offset} holds {value}");
        }
        // Anything that is not a RIFF file is heard as raw PCM.
        assert!(decode_wav(b"not a wave file at all").is_ok());
    }

    #[test]
    fn samples_without_a_format_chunk_are_refused() {
        let bytes = [
            b"RIFF".as_slice(),
            &0u32.to_le_bytes(),
            b"WAVE",
            b"data",
            &4u32.to_le_bytes(),
            &[0; 4],
        ]
        .concat();
        assert!(decode_wav(&bytes).is_err());
    }
}
