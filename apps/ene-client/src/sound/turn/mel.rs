//! Whisper's log-mel spectrogram, the features Smart Turn v3.2 reads.
//!
//! It follows the Hugging Face `WhisperFeatureExtractor(chunk_length=8)`: the
//! last eight seconds at 16 kHz, a centered 400-point Fourier transform every
//! 160 samples under a periodic Hann window, 80 Slaney mel bins, and Whisper's
//! log compression.

use anyhow::Result;
use ene_rpc::pcm::VOICE_RATE;
use realfft::{RealFftPlanner, RealToComplex, num_complex::Complex};
use std::{f32::consts::TAU, sync::Arc};

/// The samples one spectrogram covers: eight seconds.
pub(crate) const WINDOW: usize = 8 * VOICE_RATE as usize;
/// The mel bins of one frame.
pub(crate) const BINS: usize = 80;
/// The frames of one spectrogram.
pub(crate) const FRAMES: usize = WINDOW / HOP;

/// The samples one frame reads, and how far the next one starts after it.
const FRAME: usize = 400;
const HOP: usize = 160;

pub(crate) struct LogMel {
    fourier: Arc<dyn RealToComplex<f32>>,
    hann: Vec<f32>,
    /// For each mel bin, the weight of every frequency of a frame's spectrum.
    filters: Vec<Vec<f32>>,
}

impl LogMel {
    pub(crate) fn new() -> Self {
        Self {
            fourier: RealFftPlanner::new().plan_fft_forward(FRAME),
            hann: (0..FRAME)
                .map(|n| 0.5 * (1. - (TAU * n as f32 / FRAME as f32).cos()))
                .collect(),
            filters: filters(),
        }
    }

    /// The spectrogram of the last eight seconds of `samples`, `FRAMES` values
    /// for each of the `BINS` in turn. Shorter audio starts with silence.
    pub(crate) fn extract(&self, samples: &[f32]) -> Result<Vec<f32>> {
        let samples = centered(samples);
        let mut frame = self.fourier.make_input_vec();
        let mut spectrum = self.fourier.make_output_vec();
        let mut scratch = self.fourier.make_scratch_vec();
        let mut mel = vec![0.; BINS * FRAMES];
        for (at, samples) in samples.windows(FRAME).step_by(HOP).take(FRAMES).enumerate() {
            for ((value, sample), weight) in frame.iter_mut().zip(samples).zip(&self.hann) {
                *value = sample * weight;
            }
            self.fourier
                .process_with_scratch(&mut frame, &mut spectrum, &mut scratch)?;
            let power: Vec<f32> = spectrum.iter().map(Complex::norm_sqr).collect();
            for (bin, filter) in self.filters.iter().enumerate() {
                mel[bin * FRAMES + at] = filter.iter().zip(&power).map(|(w, p)| w * p).sum();
            }
        }
        Ok(compressed(&mel))
    }
}

/// The last `WINDOW` samples with half a frame mirrored onto both ends, so the
/// first frame is centered on the first sample. A sample that is not a number
/// is silence.
fn centered(samples: &[f32]) -> Vec<f32> {
    let recent = &samples[samples.len().saturating_sub(WINDOW)..];
    let mut window = vec![0.; WINDOW - recent.len()];
    window.extend(recent.iter().map(|s| if s.is_finite() { *s } else { 0. }));
    let head = window[1..=FRAME / 2].iter().rev();
    let tail = window[WINDOW - 1 - FRAME / 2..WINDOW - 1].iter().rev();
    head.chain(&window).chain(tail).copied().collect()
}

/// Whisper's compression: the logarithm, at most eight decades below the
/// loudest value, moved close to zero.
fn compressed(mel: &[f32]) -> Vec<f32> {
    let log = |value: &f32| value.max(1e-10).log10();
    let loudest = mel.iter().map(log).fold(f32::NEG_INFINITY, f32::max);
    mel.iter()
        .map(|value| (log(value).max(loudest - 8.) + 4.) / 4.)
        .collect()
}

/// Triangular filters evenly spaced on the Slaney mel scale from 0 Hz to half
/// the sample rate, each of the same area.
fn filters() -> Vec<Vec<f32>> {
    let top = f64::from(VOICE_RATE) / 2.;
    let edges: Vec<f64> = (0..BINS + 2)
        .map(|edge| hz(mel(top) * edge as f64 / (BINS + 1) as f64))
        .collect();
    let triangle = |edges: &[f64]| {
        let (lower, center, upper) = (edges[0], edges[1], edges[2]);
        (0..=FRAME / 2)
            .map(|bin| {
                let f = bin as f64 * f64::from(VOICE_RATE) / FRAME as f64;
                let height = ((f - lower) / (center - lower)).min((upper - f) / (upper - center));
                (height.max(0.) * 2. / (upper - lower)) as f32
            })
            .collect()
    };
    edges.windows(3).map(triangle).collect()
}

/// The Slaney mel scale: linear below 1000 Hz, logarithmic above.
fn mel(hz: f64) -> f64 {
    if hz < 1000. {
        hz * 3. / 200.
    } else {
        15. + (hz / 1000.).ln() * 27. / 6.4_f64.ln()
    }
}

/// The inverse of [`mel`].
fn hz(mel: f64) -> f64 {
    if mel < 15. {
        mel * 200. / 3.
    } else {
        1000. * ((mel - 15.) * 6.4_f64.ln() / 27.).exp()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(samples: &[f32]) -> Vec<f32> {
        LogMel::new().extract(samples).unwrap()
    }

    fn sine(frequency: f32, seconds: usize) -> Vec<f32> {
        (0..seconds * VOICE_RATE as usize)
            .map(|at| 0.5 * (TAU * frequency * at as f32 / VOICE_RATE as f32).sin())
            .collect()
    }

    /// The mel bin with the most energy.
    fn loudest_bin(mel: &[f32]) -> usize {
        let energy = |bin: &usize| mel[bin * FRAMES..(bin + 1) * FRAMES].iter().sum::<f32>();
        (0..BINS)
            .max_by(|a, b| energy(a).total_cmp(&energy(b)))
            .unwrap()
    }

    #[test]
    fn every_length_gives_one_finite_spectrogram_within_whispers_range() {
        let mut broken = sine(440., 1);
        broken.extend([f32::NAN, f32::INFINITY]);
        for samples in [
            Vec::new(),
            sine(440., 1),
            sine(440., 8),
            sine(440., 10),
            broken,
        ] {
            let mel = extract(&samples);
            assert_eq!(mel.len(), BINS * FRAMES);
            assert!(mel.iter().all(|value| value.is_finite()));
            let loudest = mel.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let quietest = mel.iter().copied().fold(f32::INFINITY, f32::min);
            assert!(loudest - quietest <= 2., "eight decades are two units");
        }
    }

    #[test]
    fn short_audio_lands_at_the_end() {
        let mel = extract(&sine(440., 1));
        let energy = |frames: std::ops::Range<usize>| -> f32 {
            mel.chunks(FRAMES)
                .flat_map(|bin| &bin[frames.clone()])
                .sum()
        };
        assert!(energy(700..800) > energy(0..100));
    }

    #[test]
    fn a_higher_tone_peaks_in_a_higher_bin() {
        assert!(loudest_bin(&extract(&sine(1000., 8))) > loudest_bin(&extract(&sine(250., 8))));
    }

    #[test]
    fn only_the_last_eight_seconds_count() {
        let samples = sine(440., 10);
        assert_eq!(
            extract(&samples),
            extract(&samples[2 * VOICE_RATE as usize..])
        );
    }
}
