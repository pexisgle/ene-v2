//! The mono PCM format shared by the host and desktop voice streams.
//!
//! The wire format is little-endian 16-bit mono at [`WIRE_RATE`]. Engines answer
//! at their own rate, so every clip is normalized with the same `rubato` FFT
//! filter, and the speech engines consume mono 16-bit WAV at [`VOICE_RATE`].

/// The default sample rate for capture and playback on the wire.
pub const WIRE_RATE: u32 = 24_000;
/// The rate speech recognition expects and voice-activity detection uses.
pub const VOICE_RATE: u32 = 16_000;
/// The size of one mono sample.
const SAMPLE_BYTES: usize = size_of::<i16>();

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
    samples
        .iter()
        .flat_map(|&sample| to_i16(sample).to_le_bytes())
        .collect()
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

pub use audio::{StreamingResampler, fade_in, fade_out, resample_pcm16_mono};

/// Rate conversion and edge shaping, shared by the host and the desktop.
mod audio {
    use super::{SAMPLE_BYTES, decode, encode};
    use anyhow::{Context as _, Result, bail, ensure};
    use rubato::{Indexing, Resampler as _, audioadapter_buffers::direct::InterleavedSlice};

    /// One conversion request for a finite clip: large enough for the FFT filter
    /// to be efficient, small enough that a long utterance stays cheap.
    const CLIP_CHUNK: usize = 1_024;
    /// Streaming samples converted at a time: small enough to stay inside a
    /// frame budget, large enough for the FFT filter to stay efficient.
    const STREAM_CHUNK: usize = 480;

    fn convert_error(error: impl std::fmt::Display) -> anyhow::Error {
        anyhow::anyhow!("the sample rate cannot be converted: {error}")
    }

    /// Converts 16-bit mono PCM between two rates, preserving the clip length.
    pub fn resample_pcm16_mono(pcm: &[u8], from: u32, to: u32) -> Result<Vec<u8>> {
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
            .map_err(convert_error)?;
        Ok(output.take_data())
    }

    /// The phase one step of a raised-cosine ramp has reached, from 0 to 1.
    fn ramp_phase(step: usize, ramp: usize) -> f32 {
        std::f32::consts::PI * (step as f32 + 1.) / ramp as f32
    }

    /// The phase of a ramp at `step` of `ramp`, which starts at silence so the
    /// first faded sample is silence itself.
    fn head_phase(step: usize, ramp: usize) -> f32 {
        std::f32::consts::PI * step as f32 / ramp as f32
    }

    /// Ramps the first `len` samples up from silence.
    ///
    /// The ramp covers `min(len, samples.len())` samples, so a clip shorter
    /// than the ramp it asked for is faded all the way to its end.
    pub fn fade_in(samples: &mut [f32], len: usize) {
        let ramp = len.min(samples.len());
        for (step, sample) in samples[..ramp].iter_mut().enumerate() {
            *sample *= 0.5 * (1. - head_phase(step, ramp).cos());
        }
    }

    /// Ramps the last `len` samples down into silence.
    ///
    /// The ramp covers `min(len, samples.len())` samples, so the head of a clip
    /// shorter than the ramp it asked for is faded as well.
    pub fn fade_out(samples: &mut [f32], len: usize) {
        let ramp = len.min(samples.len());
        let start = samples.len() - ramp;
        for (step, sample) in samples[start..].iter_mut().enumerate() {
            *sample *= 0.5 * (1. + ramp_phase(step, ramp).cos());
        }
    }

    /// A streaming sample-rate converter that keeps its filter state across chunks.
    pub struct StreamingResampler {
        from: u32,
        to: u32,
        inner: rubato::Fft<f32>,
        pending: Vec<f32>,
        delay: usize,
        input_frames: u64,
        output_frames: u64,
        output: Vec<f32>,
    }

    impl std::fmt::Debug for StreamingResampler {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("StreamingResampler")
                .field("from", &self.from)
                .field("to", &self.to)
                .field("pending", &self.pending.len())
                .finish_non_exhaustive()
        }
    }

    impl StreamingResampler {
        pub fn new(from: u32, to: u32) -> Result<Self> {
            Self::with_chunk(from, to, STREAM_CHUNK)
        }

        /// Builds a converter whose filter consumes `chunk` samples at a time.
        pub fn with_chunk(from: u32, to: u32, chunk: usize) -> Result<Self> {
            if from == 0 || to == 0 || chunk == 0 {
                bail!("the sample rate cannot be converted: empty rate or chunk");
            }
            let inner = rubato::Fft::<f32>::new(
                from as usize,
                to as usize,
                chunk,
                1,
                rubato::FixedSync::Input,
            )
            .map_err(convert_error)?;
            Ok(Self {
                from,
                to,
                delay: inner.output_delay(),
                input_frames: 0,
                output_frames: 0,
                inner,
                pending: Vec::with_capacity(chunk * 2),
                output: vec![0.; chunk * 4],
            })
        }

        /// Drops the filter history so the next utterance starts clean.
        pub fn reset(&mut self) {
            self.inner.reset();
            self.delay = self.inner.output_delay();
            self.input_frames = 0;
            self.output_frames = 0;
            self.pending.clear();
        }

        /// Converts everything that completes a chunk and keeps the remainder.
        pub fn push(&mut self, input: &[f32]) -> Result<Vec<f32>> {
            self.input_frames += input.len() as u64;
            self.pending.extend_from_slice(input);
            let mut converted = Vec::new();
            while self.pending.len() >= self.inner.input_frames_next() {
                self.step(&mut converted)?;
            }
            self.output_frames += converted.len() as u64;
            Ok(converted)
        }

        /// Converts one chunk, letting the resampler pad a short tail with silence.
        fn step(&mut self, converted: &mut Vec<f32>) -> Result<()> {
            let want = self.inner.input_frames_next();
            let available = self.pending.len().min(want);
            let frames = self.inner.output_frames_max();
            if self.output.len() < frames {
                self.output.resize(frames, 0.);
            }
            let source = InterleavedSlice::new(&self.pending[..available], 1, available)
                .map_err(convert_error)?;
            let mut sink = InterleavedSlice::new_mut(&mut self.output[..frames], 1, frames)
                .map_err(convert_error)?;
            let indexing = Indexing {
                partial_len: (available < want).then_some(available),
                ..Default::default()
            };
            let (consumed, produced) = self
                .inner
                .process_into_buffer(&source, &mut sink, Some(&indexing))
                .map_err(convert_error)?;
            let skip = self.delay.min(produced);
            self.delay -= skip;
            converted.extend_from_slice(&self.output[skip..produced]);
            // A flushed chunk reports the frames it padded with silence as consumed.
            self.pending.drain(..consumed.min(self.pending.len()));
            Ok(())
        }

        /// How many output samples the converter is still holding.
        ///
        /// The input that does not fill a chunk and the filter tail both wait
        /// here until more input arrives or [`Self::finish`] flushes them, so
        /// this is the audio a caller would strand by staying silent.
        pub fn stranded(&self) -> usize {
            usize::try_from(self.stranded_frames()).unwrap_or(usize::MAX)
        }

        /// The frames [`Self::finish`] would add, at the converter's own rate.
        fn stranded_frames(&self) -> u128 {
            let total = (u128::from(self.input_frames) * u128::from(self.to))
                .div_ceil(u128::from(self.from));
            total.saturating_sub(u128::from(self.output_frames))
        }

        /// Flushes the filter tail so the end of an utterance is not clipped.
        pub fn finish(&mut self) -> Result<Vec<f32>> {
            let remaining = usize::try_from(self.stranded_frames())?;
            let mut tail = Vec::new();
            while tail.len() < remaining {
                self.step(&mut tail)?;
            }
            tail.truncate(remaining);
            self.reset();
            Ok(tail)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::pcm::{VOICE_RATE, WIRE_RATE};

        fn tone(rate: u32, samples: usize) -> Vec<f32> {
            (0..samples)
                .map(|index| {
                    let phase = std::f64::consts::TAU * 440.0 * index as f64 / f64::from(rate);
                    phase.sin() as f32 * 0.5
                })
                .collect()
        }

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
            let audible = up.as_chunks::<SAMPLE_BYTES>().0;
            assert!(audible.iter().any(|pair| i16::from_le_bytes(*pair) != 0));
        }

        #[test]
        fn resampling_48khz_to_the_voice_rate_preserves_the_length() {
            let pcm = pcm_bytes(4_800);
            let down = resample_pcm16_mono(&pcm, 48_000, VOICE_RATE).unwrap();
            assert_eq!(down.len(), 1_600 * 2);
            let audible = down
                .as_chunks::<SAMPLE_BYTES>()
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
        fn the_last_samples_survive_aligned_and_partial_chunks() {
            let mut filter = StreamingResampler::new(WIRE_RATE, 48_000).unwrap();
            for n in [480, 517, 1] {
                let mut input = vec![0.; n];
                input[n.saturating_sub(40)..].fill(0.5);
                let mut output = filter.push(&input).unwrap();
                output.extend(filter.finish().unwrap());
                assert_eq!(output.len(), n * 2);
                assert!(
                    output[output.len().saturating_sub(80)..]
                        .iter()
                        .any(|v| v.abs() > 0.1)
                );
                assert_eq!(filter.finish().unwrap(), [] as [f32; 0]);
            }
        }

        #[test]
        fn upsampling_to_the_device_rate_keeps_the_duration() {
            let mut filter = StreamingResampler::new(WIRE_RATE, 48_000).unwrap();
            let input = tone(WIRE_RATE, 2_400);
            let mut produced = filter.push(&input).unwrap();
            produced.extend(filter.finish().unwrap());
            let expected = input.len() * 2;
            assert!(
                produced.len().abs_diff(expected) <= 4,
                "produced {} against about {expected}",
                produced.len()
            );
            assert!(
                produced.iter().any(|sample| sample.abs() > 0.1),
                "the converted signal must stay audible"
            );
        }

        #[test]
        fn downsampling_to_the_voice_rate_keeps_the_duration() {
            let mut filter = StreamingResampler::new(48_000, VOICE_RATE).unwrap();
            let input = tone(48_000, 4_800);
            let mut produced = filter.push(&input).unwrap();
            produced.extend(filter.finish().unwrap());
            let expected = input.len() / 3;
            assert!(
                produced.len().abs_diff(expected) <= 4,
                "produced {} against about {expected}",
                produced.len()
            );
            assert!(
                produced.iter().any(|sample| sample.abs() > 0.05),
                "the converted signal must stay audible"
            );
        }

        #[test]
        fn a_fade_in_ramps_the_head_of_a_clip_from_silence() {
            let mut samples = [1.; 8];
            fade_in(&mut samples, 4);
            let head = &samples[..4];
            assert!(
                head[0] < head[1] && head[1] < head[2] && head[2] < head[3],
                "the ramp must rise: {head:?}"
            );
            assert!(head[0] < 0.1, "the ramp starts near silence: {head:?}");
            assert!(
                samples[4..].iter().all(|sample| *sample == 1.),
                "the rest is untouched"
            );
        }

        #[test]
        fn a_fade_out_ramps_the_tail_of_a_clip_into_silence() {
            let mut samples = [1.; 8];
            fade_out(&mut samples, 4);
            let tail = &samples[4..];
            assert!(
                tail[0] > tail[1] && tail[1] > tail[2] && tail[2] > tail[3],
                "the ramp must fall: {tail:?}"
            );
            assert!(tail[3] < 0.1, "the ramp ends near silence: {tail:?}");
            assert!(
                samples[..4].iter().all(|sample| *sample == 1.),
                "the head is untouched"
            );
        }

        #[test]
        fn a_ramp_longer_than_the_clip_fades_the_whole_clip() {
            let mut short = [1.; 3];
            fade_in(&mut short, 16);
            assert!(short[0] < short[1] && short[1] < short[2]);
            let mut short = [1.; 3];
            fade_out(&mut short, 16);
            assert!(short[0] > short[1] && short[1] > short[2] && short[2] < 0.1);
            // Nothing to ramp is not an error.
            let mut empty: [f32; 0] = [];
            fade_in(&mut empty, 8);
            fade_out(&mut empty, 8);
            let mut untouched = [0.5; 2];
            fade_in(&mut untouched, 0);
            fade_out(&mut untouched, 0);
            assert_eq!(untouched, [0.5, 0.5]);
        }

        #[test]
        fn a_partial_chunk_waits_in_the_converter_until_it_is_flushed() {
            let mut filter = StreamingResampler::new(WIRE_RATE, 48_000).unwrap();
            assert_eq!(filter.stranded(), 0, "a fresh converter holds nothing");
            let produced = filter.push(&tone(WIRE_RATE, 517)).unwrap();
            let expected = 517 * 2;
            assert!(
                produced.len() < expected,
                "the rest of the packet must wait: {}",
                produced.len()
            );
            let stranded = filter.stranded();
            assert!(stranded > 0, "the tail of a packet is stranded");
            assert_eq!(
                produced.len() + stranded,
                expected,
                "what waits is exactly what is missing"
            );
            let tail = filter.finish().unwrap();
            assert_eq!(tail.len(), stranded, "finish flushes what it held");
            assert_eq!(filter.stranded(), 0);
        }

        #[test]
        fn a_streamed_conversion_never_exceeds_the_input_duration() {
            let mut filter = StreamingResampler::new(VOICE_RATE, WIRE_RATE).unwrap();
            let mut fed = 0;
            let mut produced = 0;
            for chunk in [100usize, 500, 37, 900, 480, 211, 300] {
                let input = tone(VOICE_RATE, chunk);
                fed += chunk;
                produced += filter.push(&input).unwrap().len();
            }
            let expected = (fed as f64 * 1.5).ceil() as usize;
            assert!(
                produced <= expected,
                "produced {produced} against {expected}"
            );
        }
    }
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
