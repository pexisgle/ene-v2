//! The mono PCM format shared by the host and desktop voice streams.

/// The default sample rate for capture and playback on the wire.
pub const WIRE_RATE: u32 = 24_000;
/// The size of one mono sample.
pub const SAMPLE_BYTES: usize = size_of::<i16>();

/// Converts little-endian 16-bit PCM into normalized samples.
pub fn decode(pcm: &[u8]) -> Vec<f32> {
    pcm.as_chunks::<SAMPLE_BYTES>()
        .0
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0)
        .collect()
}

/// Converts normalized samples into little-endian 16-bit PCM.
pub fn encode(samples: &[f32]) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(samples.len() * SAMPLE_BYTES);
    for &sample in samples {
        pcm.extend_from_slice(&to_i16(sample).to_le_bytes());
    }
    pcm
}

/// Clamps one sample into the 16-bit range, mapping NaN to silence.
fn to_i16(sample: f32) -> i16 {
    let value = if sample.is_finite() {
        sample.clamp(-1., 1.)
    } else {
        0.
    };
    (value * 32_767.0).round() as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_tripping_pcm_bytes_keeps_the_signal() {
        let input = [i16::MIN, -12_345, 0, 12_345, i16::MAX];
        let pcm = input
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect::<Vec<u8>>();
        let decoded = decode(&pcm);
        assert_eq!(decoded.len(), input.len());
        let expected = [-32_767_i16, -12_345, 0, 12_345, 32_766]
            .map(i16::to_le_bytes)
            .concat();
        assert_eq!(encode(&decoded), expected);
        assert_eq!(to_i16(f32::NAN), 0);
        assert_eq!(to_i16(2.0), 32_767);
        assert_eq!(to_i16(-2.0), -32_767);
    }
}
