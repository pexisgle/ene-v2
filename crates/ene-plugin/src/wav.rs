//! Incremental decoding for providers that return PCM in a WAV container.
use crate::Failure;
use std::io::{ErrorKind, Read};

/// Reads PCM16 WAV and forwards complete mono samples as the response arrives.
/// Stereo input is mixed to mono. The callback receives the source sampling rate.
pub fn stream_wav(
    input: impl Read,
    mut audio: impl FnMut(&[u8], u32) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let wav = wav_codec::WavReader::new(input.take(16 * 1024 * 1024))
        .map_err(|_| Failure::new("invalid_wav_header"))?;
    let spec = wav.spec();
    if spec.sample_format != wav_codec::SampleFormat::Int
        || spec.bits_per_sample != 16
        || wav.spec_ex().bytes_per_sample != 2
        || !(1..=2).contains(&spec.channels)
        || !(8_000..=192_000).contains(&spec.sample_rate)
    {
        return Err(Failure::new("unsupported_wav_format"));
    }
    let mut remaining = u64::from(wav.len()) * 2;
    if remaining == 0 || remaining > 12 * 1024 * 1024 {
        return Err(Failure::new("invalid_wav_length"));
    }
    let mut reader = wav.into_inner();
    let frame = usize::from(spec.channels) * 2;
    let mut buf = vec![0; 16 * 1024];
    let mut carry = 0;
    while remaining > 0 {
        let limit = (buf.len() - carry).min(remaining as usize);
        let n = match reader.read(&mut buf[carry..carry + limit]) {
            Ok(n) if n > 0 => n,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            _ => return Err(Failure::new("incomplete_wav_audio")),
        };
        remaining -= n as u64;
        let received = carry + n;
        let complete = received - received % frame;
        if complete != 0 {
            if spec.channels == 2 {
                for i in 0..complete / 4 {
                    let left = i16::from_le_bytes([buf[i * 4], buf[i * 4 + 1]]);
                    let right = i16::from_le_bytes([buf[i * 4 + 2], buf[i * 4 + 3]]);
                    let mono = ((i32::from(left) + i32::from(right)) / 2) as i16;
                    buf[i * 2..i * 2 + 2].copy_from_slice(&mono.to_le_bytes());
                }
            }
            audio(
                &buf[..complete / usize::from(spec.channels)],
                spec.sample_rate,
            )?;
        }
        buf.copy_within(complete..received, 0);
        carry = received - complete;
    }
    if carry != 0 {
        return Err(Failure::new("incomplete_wav_audio"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fragmented<'a>(&'a [u8]);
    impl Read for Fragmented<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = buf.len().min(1);
            self.0.read(&mut buf[..count])
        }
    }

    #[test]
    fn headers_and_frames_can_span_reads() {
        let mut bytes = Vec::new();
        let spec = wav_codec::WavSpec {
            channels: 2,
            sample_rate: 24_000,
            bits_per_sample: 16,
            sample_format: wav_codec::SampleFormat::Int,
        };
        let mut writer = wav_codec::WavWriter::new(std::io::Cursor::new(&mut bytes), spec).unwrap();
        for sample in [2i16, 4, -3, -5] {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        let mut output = Vec::new();
        stream_wav(Fragmented(&bytes), |chunk, rate| {
            assert_eq!(rate, 24_000);
            output.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert_eq!(output, [3i16.to_le_bytes(), (-4i16).to_le_bytes()].concat());
        bytes.pop();
        assert!(stream_wav(Fragmented(&bytes), |_, _| Ok(())).is_err());
    }
}
