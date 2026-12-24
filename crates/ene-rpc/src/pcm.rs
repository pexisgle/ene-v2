//! The mono PCM format shared by the host and desktop voice streams.
//!
//! The wire format is little-endian 16-bit mono at [`WIRE_RATE`]. Engines answer
//! at their own rate, so every clip is normalized with the same `rubato` FFT
//! filter, and the speech engines consume mono 16-bit WAV at [`VOICE_RATE`].

use anyhow::{Result, ensure};
use rubato::{Indexing, Resampler as _, audioadapter_buffers::direct::InterleavedSlice};
use std::f32::consts::PI;

/// The rate of everything the host says.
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

/// Converts normalized samples into little-endian 16-bit PCM. What is too loud is
/// clipped, and what is no number is silent.
pub fn encode(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| ((sample * 32_768.0).round() as i16).to_le_bytes())
        .collect()
}

/// Samples converted at a time: few enough to stay inside a frame budget,
/// enough for the FFT filter to stay efficient.
const CHUNK: usize = 480;

fn convert_error(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("the sample rate cannot be converted: {error}")
}

/// Converts 16-bit mono PCM between two rates, preserving the clip length.
pub fn resample_pcm16_mono(pcm: &[u8], from: u32, to: u32) -> Result<Vec<u8>> {
    ensure!(
        pcm.len().is_multiple_of(SAMPLE_BYTES),
        "the audio has an odd number of PCM bytes"
    );
    if from == to {
        return Ok(pcm.to_vec());
    }
    let mut resampler = StreamingResampler::new(to);
    let mut converted = resampler.push(from, &decode(pcm))?;
    converted.extend(resampler.finish()?);
    Ok(encode(&converted))
}

/// Ramps the first `len` samples up from silence, or all of a shorter clip.
pub fn fade_in(samples: &mut [f32], len: usize) {
    let end = len.min(samples.len());
    ramp_up(samples[..end].iter_mut());
}

/// Ramps the last `len` samples down into silence, or all of a shorter clip.
pub fn fade_out(samples: &mut [f32], len: usize) {
    let start = samples.len().saturating_sub(len);
    ramp_up(samples[start..].iter_mut().rev());
}

/// Raises `samples` from silence along half a cosine, in the order they come.
fn ramp_up<'a>(samples: impl ExactSizeIterator<Item = &'a mut f32>) {
    let ramp = samples.len() as f32;
    for (step, sample) in samples.enumerate() {
        *sample *= 0.5 * (1. - (PI * step as f32 / ramp).cos());
    }
}

/// Converts a stream of audio to one sample rate, whatever rate it arrives at.
///
/// The filter keeps its state between pushes, and audio already at the rate
/// passes straight through.
#[derive(Debug)]
pub struct StreamingResampler {
    to: u32,
    /// The filter for the rate heard last, unless that is the target itself.
    filter: Option<Filter>,
}

impl StreamingResampler {
    pub const fn new(to: u32) -> Self {
        Self { to, filter: None }
    }

    /// Converts everything that completes a chunk and keeps the remainder.
    pub fn push(&mut self, from: u32, input: &[f32]) -> Result<Vec<f32>> {
        let mut converted = Vec::new();
        if from != self.filter.as_ref().map_or(self.to, |filter| filter.from) {
            // The old filter leaves what it held, so a new rate loses no audio.
            converted = self.finish()?;
            self.filter = (from != self.to)
                .then(|| Filter::new(from, self.to))
                .transpose()?;
        }
        match &mut self.filter {
            Some(filter) => converted.extend(filter.push(input)?),
            None => converted.extend_from_slice(input),
        }
        Ok(converted)
    }

    /// Flushes the filter tail so the end of an utterance is not clipped.
    pub fn finish(&mut self) -> Result<Vec<f32>> {
        self.filter
            .as_mut()
            .map_or_else(|| Ok(Vec::new()), Filter::finish)
    }
}

/// The filter between two different rates.
struct Filter {
    from: u32,
    to: u32,
    inner: rubato::Fft<f32>,
    /// The input that does not fill a chunk yet.
    pending: Vec<f32>,
    /// Where the filter writes one converted chunk.
    output: Vec<f32>,
    /// Samples of silence the filter still answers before the first real one.
    delay: usize,
    taken: u64,
    given: u64,
}

impl std::fmt::Debug for Filter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Filter")
            .field("from", &self.from)
            .field("to", &self.to)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl Filter {
    fn new(from: u32, to: u32) -> Result<Self> {
        ensure!(from > 0 && to > 0, "the audio has no sample rate");
        let inner = rubato::Fft::<f32>::new(
            from as usize,
            to as usize,
            CHUNK,
            1,
            rubato::FixedSync::Input,
        )
        .map_err(convert_error)?;
        Ok(Self {
            from,
            to,
            pending: Vec::new(),
            output: vec![0.; inner.output_frames_max()],
            delay: inner.output_delay(),
            taken: 0,
            given: 0,
            inner,
        })
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.delay = self.inner.output_delay();
        self.taken = 0;
        self.given = 0;
        self.pending.clear();
    }

    fn push(&mut self, input: &[f32]) -> Result<Vec<f32>> {
        self.taken += input.len() as u64;
        self.pending.extend_from_slice(input);
        let pending = std::mem::take(&mut self.pending);
        let (chunks, rest) = pending.as_chunks::<CHUNK>();
        let mut converted = Vec::new();
        for chunk in chunks {
            self.convert(chunk, &mut converted)?;
        }
        self.pending = rest.to_vec();
        self.given += converted.len() as u64;
        Ok(converted)
    }

    /// Converts one chunk; the filter pads a short one with silence.
    fn convert(&mut self, chunk: &[f32], converted: &mut Vec<f32>) -> Result<()> {
        let room = self.output.len();
        let source = InterleavedSlice::new(chunk, 1, chunk.len()).map_err(convert_error)?;
        let mut sink =
            InterleavedSlice::new_mut(&mut self.output, 1, room).map_err(convert_error)?;
        let indexing = Indexing {
            partial_len: (chunk.len() < CHUNK).then_some(chunk.len()),
            ..Default::default()
        };
        let (_, produced) = self
            .inner
            .process_into_buffer(&source, &mut sink, Some(&indexing))
            .map_err(convert_error)?;
        let skip = self.delay.min(produced);
        self.delay -= skip;
        converted.extend_from_slice(&self.output[skip..produced]);
        Ok(())
    }

    /// How many output samples are still to come: those of the input that does not
    /// fill a chunk, and the filter's tail.
    fn stranded(&self) -> usize {
        let whole = (self.taken * u64::from(self.to)).div_ceil(u64::from(self.from));
        whole.saturating_sub(self.given) as usize
    }

    fn finish(&mut self) -> Result<Vec<f32>> {
        let stranded = self.stranded();
        let mut rest = std::mem::take(&mut self.pending);
        let mut tail = Vec::new();
        while tail.len() < stranded {
            self.convert(&rest, &mut tail)?;
            rest.clear();
        }
        tail.truncate(stranded);
        self.reset();
        Ok(tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let phase = std::f64::consts::TAU * 440.0 * index as f64 / f64::from(rate);
                phase.sin() as f32 * 0.5
            })
            .collect()
    }

    #[test]
    fn a_converted_clip_is_the_same_tone_at_the_new_rate() {
        for (from, to) in [
            (22_050, VOICE_RATE),
            (44_100, VOICE_RATE),
            (48_000, WIRE_RATE),
            (VOICE_RATE, WIRE_RATE),
        ] {
            let clip = resample_pcm16_mono(&encode(&tone(from, from as usize)), from, to);
            let clip = decode(&clip.unwrap());
            let expected = tone(to, to as usize);
            assert_eq!(clip.len(), expected.len());
            // The filter rings at the edges of a clip that starts at once.
            let inside = 1_200..to as usize - 1_200;
            for (sample, expected) in clip[inside.clone()].iter().zip(&expected[inside]) {
                assert!(
                    (sample - expected).abs() < 0.01,
                    "{sample} against {expected}"
                );
            }
        }
    }

    #[test]
    fn identity_and_empty_clips_round_trip_untouched() {
        let pcm = encode(&tone(WIRE_RATE, 64));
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
        let mut filter = StreamingResampler::new(48_000);
        for n in [480, 517, 1] {
            let mut input = vec![0.; n];
            input[n.saturating_sub(40)..].fill(0.5);
            let mut output = filter.push(WIRE_RATE, &input).unwrap();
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
    fn equal_rates_hand_every_sample_straight_through() {
        let mut same = StreamingResampler::new(VOICE_RATE);
        let input = tone(VOICE_RATE, 333);
        assert_eq!(same.push(VOICE_RATE, &input).unwrap(), input);
        assert_eq!(same.finish().unwrap(), [] as [f32; 0]);
        assert!(same.push(0, &input).is_err(), "no rate is not a rate");
    }

    #[test]
    fn a_change_of_rate_loses_no_audio() {
        let mut resampler = StreamingResampler::new(48_000);
        let mut produced = resampler.push(WIRE_RATE, &tone(WIRE_RATE, 1_000)).unwrap();
        produced.extend(
            resampler
                .push(VOICE_RATE, &tone(VOICE_RATE, 1_000))
                .unwrap(),
        );
        produced.extend(resampler.push(48_000, &tone(48_000, 1_000)).unwrap());
        assert_eq!(produced.len(), 2_000 + 3_000 + 1_000);
    }

    #[test]
    fn a_stream_in_pieces_sounds_like_the_whole_clip() {
        let clip = tone(VOICE_RATE, 2_528);
        let mut resampler = StreamingResampler::new(WIRE_RATE);
        let mut whole = resampler.push(VOICE_RATE, &clip).unwrap();
        whole.extend(resampler.finish().unwrap());
        assert_eq!(whole.len(), clip.len() * 3 / 2);
        let (mut pieces, mut rest) = (Vec::new(), clip.as_slice());
        for size in [100, 500, 37, 900, 480, 211, 300] {
            let (piece, after) = rest.split_at(size);
            pieces.extend(resampler.push(VOICE_RATE, piece).unwrap());
            rest = after;
        }
        pieces.extend(resampler.finish().unwrap());
        assert_eq!(pieces, whole);
    }

    /// A fade ramps four samples of a clip of eight, sample by sample, from or
    /// into near silence, and leaves the other half untouched.
    #[test]
    fn a_fade_ramps_four_of_eight_samples() {
        let mut samples = [1.; 8];
        fade_in(&mut samples, 4);
        let head = &samples[..4];
        assert!(head.is_sorted_by(|a, b| a < b), "the ramp rises: {head:?}");
        assert!(head[0] < 0.1, "the ramp starts near silence: {head:?}");
        assert!(
            samples[4..].iter().all(|&sample| sample == 1.),
            "the tail is untouched"
        );

        // A fade out is a fade in of the clip read backwards.
        let mut samples = [1.; 8];
        fade_out(&mut samples, 4);
        let mut expected = [1.; 8];
        fade_in(&mut expected, 4);
        expected.reverse();
        assert_eq!(samples, expected);
    }

    /// A ramp longer than the clip fades all of it; an empty clip and a ramp of
    /// zero have nothing to fade.
    #[test]
    fn a_ramp_longer_than_the_clip_fades_the_whole_clip() {
        let mut short = [1.; 3];
        fade_in(&mut short, 16);
        assert!(
            short.is_sorted_by(|a, b| a < b),
            "the whole clip rises: {short:?}"
        );
        let mut short = [1.; 3];
        fade_out(&mut short, 16);
        assert!(
            short.is_sorted_by(|a, b| a > b),
            "the whole clip falls: {short:?}"
        );
        assert!(short[2] < 0.1, "and ends near silence: {short:?}");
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
    fn samples_survive_the_wire_and_nothing_wraps_around() {
        let pcm = [i16::MIN, -12_345, 0, 12_345, i16::MAX].map(i16::to_le_bytes);
        let pcm = pcm.concat();
        assert_eq!(encode(&decode(&pcm)), pcm);
        let clipped = [i16::MIN, i16::MAX, 0].map(i16::to_le_bytes);
        assert_eq!(encode(&[-2.0, 2.0, f32::NAN]), clipped.concat());
    }
}
