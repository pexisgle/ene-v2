//! Whisper-compatible 80-bin log-mel spectrogram extraction.
//!
//! Produces the `input_features` tensor expected by Smart Turn v3.2
//! (`smart-turn-v3.2-cpu.onnx`): a `[1, 80, 800]` `f32` tensor laid out as
//! `[mel_bin][frame]`. The pipeline mirrors the Hugging Face
//! `WhisperFeatureExtractor(chunk_length=8)` defaults: 8-second windows at
//! 16 kHz, a centered 400-point STFT with a 160-sample hop, a periodic Hann
//! window, a Slaney-normalized 80-bin mel filterbank and Whisper's log
//! compression. Pure Rust, no new dependencies.

use std::f32::consts::PI;
use std::sync::OnceLock;

pub const SAMPLE_RATE: usize = 16_000;
pub const WINDOW_SECONDS: usize = 8;
pub const WINDOW_SAMPLES: usize = SAMPLE_RATE * WINDOW_SECONDS;
pub const N_FFT: usize = 400;
pub const HOP_LENGTH: usize = 160;
pub const N_MELS: usize = 80;
pub const N_FRAMES: usize = WINDOW_SAMPLES / HOP_LENGTH;

/// Number of real FFT output bins (`N_FFT / 2 + 1`).
const N_SPECTRUM_BINS: usize = N_FFT / 2 + 1;
/// Floor applied before the logarithm, matching Whisper.
const LOG_FLOOR: f32 = 1e-10;
/// Whisper clamps the log spectrum to `max - 8.0` before normalizing.
const LOG_MAX_RANGE: f32 = 8.0;

/// A minimal complex `f32` pair for the FFT.
#[derive(Clone, Copy)]
struct Cf32 {
    re: f32,
    im: f32,
}

impl Cf32 {
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }
}

/// Cached roots of unity `exp(-2*pi*i*k/N_FFT)` for `k in 0..N_FFT`.
///
/// Every recursion size divides `N_FFT`, so this single table serves all
/// levels: `W(n)^j = roots[j * N_FFT / n]`.
fn fft_roots() -> &'static [Cf32] {
    static ROOTS: OnceLock<Vec<Cf32>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        (0..N_FFT)
            .map(|k| {
                let angle = -2.0 * PI * k as f32 / N_FFT as f32;
                Cf32 {
                    re: angle.cos(),
                    im: angle.sin(),
                }
            })
            .collect()
    })
}

/// Smallest prime factor of `n` with its cofactor; `400 = 2^4 * 5^2`, so the
/// fallback (prime `n`) is never hit in this pipeline.
fn split_factor(n: usize) -> (usize, usize) {
    for radix in [2, 3, 5] {
        if n.is_multiple_of(radix) {
            return (radix, n / radix);
        }
    }
    (n, 1)
}

/// In-place mixed-radix Cooley-Tukey FFT over `n` elements starting at `off`
/// with the given `stride`. Elements at `off + j*stride` for `j < r` form the
/// sub-transforms; `scratch` is reused across the whole call tree so no
/// per-frame allocation happens.
fn fft_inplace(
    buf: &mut [Cf32],
    off: usize,
    stride: usize,
    n: usize,
    scratch: &mut Vec<Cf32>,
    roots: &[Cf32],
) {
    if n <= 1 {
        return;
    }
    let (radix, m) = split_factor(n);
    for j in 0..radix {
        fft_inplace(buf, off + j * stride, stride * radix, m, scratch, roots);
    }
    scratch.clear();
    scratch.resize(n, Cf32 { re: 0.0, im: 0.0 });
    for k in 0..m {
        for l in 0..radix {
            let mut acc = Cf32 { re: 0.0, im: 0.0 };
            for j in 0..radix {
                let y = buf[off + j * stride + k * stride * radix];
                // W(n)^(j*k), W(radix)^(j*l): both index into the shared table.
                let w = roots[j * k * (N_FFT / n)];
                let wr = roots[(j * l * (N_FFT / radix)) % N_FFT];
                let t = w.mul(y).mul(wr);
                acc.re += t.re;
                acc.im += t.im;
            }
            scratch[k + l * m] = acc;
        }
    }
    for idx in 0..n {
        buf[off + idx * stride] = scratch[idx];
    }
}

/// Periodic Hann window of length `N_FFT`, matching `scipy.signal.hann`
/// with `sym=False`: `0.5 * (1 - cos(2*pi*n/N_FFT))`.
fn hann_window() -> &'static [f32] {
    static WINDOW: OnceLock<Vec<f32>> = OnceLock::new();
    WINDOW.get_or_init(|| {
        (0..N_FFT)
            .map(|n| 0.5 * (1.0 - (2.0 * PI * n as f32 / N_FFT as f32).cos()))
            .collect()
    })
}

/// Slaney mel scale: linear below 1000 Hz, log above.
fn hz_to_slaney_mel(hz: f64) -> f64 {
    if hz < 1000.0 {
        hz / (200.0 / 3.0)
    } else {
        15.0 + (hz / 1000.0).ln() * 27.0 / 6.4_f64.ln()
    }
}

/// Inverse of [`hz_to_slaney_mel`].
fn slaney_mel_to_hz(mel: f64) -> f64 {
    if mel < 15.0 {
        mel * (200.0 / 3.0)
    } else {
        1000.0 * ((mel - 15.0) * 6.4_f64.ln() / 27.0).exp()
    }
}

/// Flat 80-bin Slaney mel filterbank over `N_SPECTRUM_BINS` power bins
/// (0 Hz to 8000 Hz), area-normalized like `librosa.filters.mel(..., htk=False,
/// norm="slaney")`. Layout: `[mel_bin * N_SPECTRUM_BINS + fft_bin]`.
fn mel_filterbank() -> &'static [f32] {
    static FILTERS: OnceLock<Vec<f32>> = OnceLock::new();
    FILTERS.get_or_init(|| {
        let n_points = N_MELS + 2;
        let top_mel = hz_to_slaney_mel(SAMPLE_RATE as f64 / 2.0);
        let points: Vec<f64> = (0..n_points)
            .map(|i| slaney_mel_to_hz(top_mel * i as f64 / (n_points - 1) as f64))
            .collect();
        let mut fb = vec![0.0f32; N_MELS * N_SPECTRUM_BINS];
        for mel in 0..N_MELS {
            let lower = points[mel];
            let center = points[mel + 1];
            let upper = points[mel + 2];
            let enorm = 2.0 / (upper - lower);
            for bin in 0..N_SPECTRUM_BINS {
                let f = bin as f64 * SAMPLE_RATE as f64 / N_FFT as f64;
                let up = (f - lower) / (center - lower);
                let down = (upper - f) / (upper - center);
                let weight = up.min(down).max(0.0) * enorm;
                fb[mel * N_SPECTRUM_BINS + bin] = weight as f32;
            }
        }
        fb
    })
}

/// Frames `samples` into the fixed 8-second window following pipecat-ai
/// smart-turn's `truncate_audio_to_last_n_seconds`: keep the last
/// `WINDOW_SAMPLES` when longer, zero-pad at the front when shorter, and
/// replace non-finite samples with silence.
fn windowed_signal(samples: &[f32]) -> Vec<f32> {
    let mut frame = vec![0.0f32; WINDOW_SAMPLES];
    if samples.len() >= WINDOW_SAMPLES {
        let start = samples.len() - WINDOW_SAMPLES;
        for (dst, src) in frame.iter_mut().zip(&samples[start..]) {
            *dst = if src.is_finite() { *src } else { 0.0 };
        }
    } else {
        let offset = WINDOW_SAMPLES - samples.len();
        for (i, src) in samples.iter().enumerate() {
            frame[offset + i] = if src.is_finite() { *src } else { 0.0 };
        }
    }
    frame
}

/// Reflect-pads the signal by `N_FFT / 2` on both sides (`center=True`).
fn reflect_padded(frame: &[f32]) -> Vec<f32> {
    let half = N_FFT / 2;
    let mut padded = vec![0.0f32; WINDOW_SAMPLES + N_FFT];
    for (p, dst) in padded.iter_mut().enumerate() {
        let j = p as isize - half as isize;
        let idx = if j < 0 {
            -j as usize
        } else {
            let u = j as usize;
            if u < WINDOW_SAMPLES {
                u
            } else {
                2 * WINDOW_SAMPLES - 2 - u
            }
        };
        *dst = frame[idx];
    }
    padded
}

/// Power spectrum (`re^2 + im^2`) for each of the `N_FRAMES` frames.
/// Layout: `[frame * N_SPECTRUM_BINS + fft_bin]`.
fn power_spectrum(padded: &[f32]) -> Vec<f32> {
    let window = hann_window();
    let roots = fft_roots();
    let mut spec = vec![0.0f32; N_FRAMES * N_SPECTRUM_BINS];
    let mut buf = vec![Cf32 { re: 0.0, im: 0.0 }; N_FFT];
    let mut scratch: Vec<Cf32> = Vec::with_capacity(N_FFT);
    for t in 0..N_FRAMES {
        let start = t * HOP_LENGTH;
        for i in 0..N_FFT {
            buf[i].re = padded[start + i] * window[i];
            buf[i].im = 0.0;
        }
        fft_inplace(&mut buf, 0, 1, N_FFT, &mut scratch, roots);
        for k in 0..N_SPECTRUM_BINS {
            let bin = &buf[k];
            spec[t * N_SPECTRUM_BINS + k] = bin.re * bin.re + bin.im * bin.im;
        }
    }
    spec
}

/// Applies the filterbank and Whisper's log compression:
/// `log10(max(mel, 1e-10))`, clamped to `max - 8.0`, then `(x + 4) / 4`.
fn log_mel_from_spectrum(spec: &[f32], fb: &[f32]) -> Vec<f32> {
    let mut mel_spec = vec![0.0f32; N_MELS * N_FRAMES];
    for mel in 0..N_MELS {
        let row = &fb[mel * N_SPECTRUM_BINS..(mel + 1) * N_SPECTRUM_BINS];
        for t in 0..N_FRAMES {
            let frame = &spec[t * N_SPECTRUM_BINS..(t + 1) * N_SPECTRUM_BINS];
            mel_spec[mel * N_FRAMES + t] = row.iter().zip(frame).map(|(w, p)| w * p).sum();
        }
    }
    let max_log = mel_spec
        .iter()
        .fold(f32::NEG_INFINITY, |acc, &v| {
            acc.max(v.max(LOG_FLOOR).log10())
        })
        .max(LOG_FLOOR.log10());
    mel_spec
        .iter()
        .map(|&v| {
            let log_spec = v.max(LOG_FLOOR).log10().max(max_log - LOG_MAX_RANGE);
            (log_spec + 4.0) / 4.0
        })
        .collect()
}

/// Whisper-compatible 80-bin log-mel spectrogram of the last 8 seconds.
///
/// Returns a flat row-major `Vec<f32>` of length `N_MELS * N_FRAMES` laid out
/// as `[mel_bin][frame]`, ready for Smart Turn v3.2's `[1, 80, 800]`
/// `input_features`.
pub fn whisper_log_mel_8s(samples: &[f32]) -> Vec<f32> {
    let frame = windowed_signal(samples);
    let padded = reflect_padded(&frame);
    let spec = power_spectrum(&padded);
    log_mel_from_spectrum(&spec, mel_filterbank())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic sine wave of the given frequency, duration and amplitude.
    fn sine(freq: f32, secs: usize, amp: f32) -> Vec<f32> {
        (0..secs * SAMPLE_RATE)
            .map(|i| amp * (2.0 * PI * freq * i as f32 / SAMPLE_RATE as f32).sin())
            .collect()
    }

    /// Total log-mel energy in frames `[lo, hi)` summed over all mel bins.
    fn frame_energy(out: &[f32], lo: usize, hi: usize) -> f32 {
        (0..N_MELS)
            .map(|mel| (lo..hi).map(|t| out[mel * N_FRAMES + t]).sum::<f32>())
            .sum()
    }

    /// The mel bin with the highest mean energy.
    fn peak_mel_bin(out: &[f32]) -> usize {
        let mut best = 0;
        let mut best_sum = f32::NEG_INFINITY;
        for mel in 0..N_MELS {
            let sum: f32 = out[mel * N_FRAMES..(mel + 1) * N_FRAMES].iter().sum();
            if sum > best_sum {
                best_sum = sum;
                best = mel;
            }
        }
        best
    }

    #[test]
    fn output_length_is_exact_for_all_input_lengths() {
        assert_eq!(whisper_log_mel_8s(&[]).len(), N_MELS * N_FRAMES);
        assert_eq!(
            whisper_log_mel_8s(&sine(440.0, 1, 0.5)).len(),
            N_MELS * N_FRAMES
        );
        assert_eq!(
            whisper_log_mel_8s(&sine(440.0, 8, 0.5)).len(),
            N_MELS * N_FRAMES
        );
        assert_eq!(
            whisper_log_mel_8s(&sine(440.0, 10, 0.5)).len(),
            N_MELS * N_FRAMES
        );
    }

    #[test]
    fn values_are_finite_and_within_whisper_range() {
        let out = whisper_log_mel_8s(&sine(440.0, 8, 0.5));
        assert!(out.iter().all(|v| v.is_finite()));
        // Whisper clamps the log spectrum to `max - 8.0` before `(x + 4) / 4`,
        // so the whole output spans at most `8.0 / 4.0 = 2.0` in log units.
        let min = out.iter().fold(f32::INFINITY, |acc, &v| acc.min(v));
        let max = out.iter().fold(f32::NEG_INFINITY, |acc, &v| acc.max(v));
        assert!(
            max - min <= 2.0,
            "span {max} - {min} exceeds Whisper's clamp"
        );
        assert!((-2.0..=3.0).contains(&min) && (-2.0..=3.0).contains(&max));
    }

    #[test]
    fn non_finite_samples_are_replaced_with_silence() {
        let mut samples = sine(440.0, 1, 0.5);
        samples.push(f32::NAN);
        samples.push(f32::INFINITY);
        let out = whisper_log_mel_8s(&samples);
        assert_eq!(out.len(), N_MELS * N_FRAMES);
        assert!(out.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn short_input_is_front_padded_so_speech_lands_at_the_end() {
        let out = whisper_log_mel_8s(&sine(440.0, 1, 0.5));
        let tail = frame_energy(&out, 700, N_FRAMES);
        let head = frame_energy(&out, 0, 600);
        assert!(tail > head, "tail energy {tail} should exceed head {head}");
    }

    #[test]
    fn higher_tone_peaks_in_a_higher_mel_bin() {
        let high = peak_mel_bin(&whisper_log_mel_8s(&sine(1000.0, 8, 0.5)));
        let low = peak_mel_bin(&whisper_log_mel_8s(&sine(250.0, 8, 0.5)));
        assert!(
            high > low,
            "1000 Hz bin {high} should exceed 250 Hz bin {low}"
        );
    }

    #[test]
    fn long_input_keeps_only_the_last_eight_seconds() {
        let silence = vec![0.0f32; 8 * SAMPLE_RATE];
        let mut noisy = sine(3000.0, 2, 1.0);
        noisy.extend_from_slice(&silence);
        assert_eq!(whisper_log_mel_8s(&noisy), whisper_log_mel_8s(&silence));
    }

    #[test]
    fn ten_seconds_match_their_last_eight_seconds() {
        let samples = sine(440.0, 10, 0.5);
        let tail = &samples[2 * SAMPLE_RATE..];
        assert_eq!(whisper_log_mel_8s(&samples), whisper_log_mel_8s(tail));
    }
}
