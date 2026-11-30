//! PCM conversion and streaming sample-rate conversion built on `rubato`.

use anyhow::{Result, bail};
use rubato::Resampler;
use rubato::audioadapter_buffers::direct::InterleavedSlice;

/// The rate the voice-activity detector requires.
pub(crate) const VAD_RATE: u32 = 16_000;
/// Samples converted at a time: small enough to stay inside a frame budget,
/// large enough for the FFT filter to stay efficient.
const STREAM_CHUNK: usize = 480;

fn convert_error(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("the sample rate cannot be converted: {error}")
}

/// A streaming sample-rate converter that keeps its filter state across chunks.
pub(crate) struct StreamingResampler {
    from: u32,
    to: u32,
    inner: rubato::Fft<f32>,
    pending: Vec<f32>,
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
    pub(crate) fn new(from: u32, to: u32) -> Result<Self> {
        Self::with_chunk(from, to, STREAM_CHUNK)
    }

    pub(super) fn with_chunk(from: u32, to: u32, chunk: usize) -> Result<Self> {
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
            inner,
            pending: Vec::with_capacity(chunk * 2),
            output: vec![0.; chunk * 4],
        })
    }

    /// Drops the filter history so the next utterance starts clean.
    pub(crate) fn reset(&mut self) {
        self.inner.reset();
        self.pending.clear();
    }

    /// Converts everything that completes a chunk and keeps the remainder.
    pub(crate) fn push(&mut self, input: &[f32]) -> Result<Vec<f32>> {
        self.pending.extend_from_slice(input);
        let mut converted = Vec::new();
        loop {
            let want = self.inner.input_frames_next();
            if self.pending.len() < want {
                break;
            }
            let (consumed, produced) = self.step(want)?;
            converted.extend_from_slice(&self.output[..produced]);
            self.pending.drain(..consumed);
        }
        Ok(converted)
    }

    fn step(&mut self, want: usize) -> Result<(usize, usize)> {
        let frames = self.inner.output_frames_max();
        if self.output.len() < frames {
            self.output.resize(frames, 0.);
        }
        let source =
            InterleavedSlice::new(&self.pending[..want], 1, want).map_err(convert_error)?;
        let mut sink = InterleavedSlice::new_mut(&mut self.output[..frames], 1, frames)
            .map_err(convert_error)?;
        self.inner
            .process_into_buffer(&source, &mut sink, None)
            .map_err(convert_error)
    }

    /// Flushes the filter tail so the end of an utterance is not clipped.
    pub(crate) fn finish(&mut self) -> Result<Vec<f32>> {
        if self.pending.is_empty() {
            self.reset();
            return Ok(Vec::new());
        }
        let remainder = self.pending.len();
        let want = self.inner.input_frames_next();
        if !remainder.is_multiple_of(want) {
            let pad = want - remainder % want;
            self.pending.resize(remainder + pad, 0.);
        }
        let mut tail = self.push(&[])?;
        let expected = ((remainder as f64) * f64::from(self.to) / f64::from(self.from)).ceil();
        let expected = expected as usize;
        if self.inner.output_delay() > 0 && tail.len() < expected {
            let flush = vec![0.; want];
            tail.extend(self.push(&flush)?);
        }
        tail.truncate(expected);
        self.reset();
        Ok(tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_rpc::pcm::WIRE_RATE;

    fn tone(rate: u32, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let phase = std::f64::consts::TAU * 440.0 * index as f64 / f64::from(rate);
                phase.sin() as f32 * 0.5
            })
            .collect()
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
    fn downsampling_to_the_vad_rate_keeps_the_duration() {
        let mut filter = StreamingResampler::new(48_000, VAD_RATE).unwrap();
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
    fn a_streamed_conversion_never_exceeds_the_input_duration() {
        let mut filter = StreamingResampler::new(VAD_RATE, WIRE_RATE).unwrap();
        let mut fed = 0;
        let mut produced = 0;
        for chunk in [100usize, 500, 37, 900, 480, 211, 300] {
            let input = tone(VAD_RATE, chunk);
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
