//! Pluggable voice-activity detectors: the bundled `earshot` scorer and the
//! pinned Silero v6.2 ONNX model.
//!
//! Both engines share the [`VadDetector`] interface, so the gate can start on
//! `earshot` while the ONNX models download and hot-swap to Silero once they
//! are ready. The engines only differ in their frame size: `earshot` scores
//! 16 ms frames and Silero 32 ms frames, both at 16 kHz.

use anyhow::{Context, Result, bail};
use ort::session::Session;
use ort::value::{Shape, Tensor, ValueType};
use std::fmt;
use std::path::Path;

/// `earshot`'s frame: 16 ms of 16 kHz audio.
pub(crate) const EARSHOT_FRAME_SAMPLES: usize = 256;
/// Silero v6.2's frame: 32 ms of 16 kHz audio.
pub(crate) const SILERO_FRAME_SAMPLES: usize = 512;
/// Silero's rolling sample context, prepended to every frame.
const SILERO_CONTEXT: usize = 64;
/// Silero's recurrent state: `[2, 1, 128]`.
const SILERO_STATE: usize = 2 * 128;
/// The sample rate both Silero and the gate work at.
const SILERO_RATE: i64 = 16_000;

/// One frame of audio scored for voice activity.
pub(crate) trait VadDetector: Send {
    /// How many 16 kHz samples one scored frame holds.
    fn frame_samples(&self) -> usize;
    /// Scores one frame of its own size, returning a `0..=1` probability.
    fn predict(&mut self, frame: &[f32]) -> f32;
    /// Forgets everything learned, so a reused detector starts clean.
    fn reset(&mut self);
}

/// The `earshot` detector the client bundles, wrapped behind the trait.
pub(crate) struct EarshotVad(pub(crate) Box<earshot::Detector>);

impl EarshotVad {
    pub(crate) fn new() -> Self {
        Self(earshot::Detector::default_boxed())
    }
}

impl Default for EarshotVad {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for EarshotVad {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EarshotVad")
    }
}

impl VadDetector for EarshotVad {
    fn frame_samples(&self) -> usize {
        EARSHOT_FRAME_SAMPLES
    }

    fn predict(&mut self, frame: &[f32]) -> f32 {
        // The bundled scorer only accepts whole frames of its own size; a
        // wrong-size frame scores as silence instead of tripping its assert.
        if frame.len() != EARSHOT_FRAME_SAMPLES {
            return 0.0;
        }
        self.0.predict(frame).as_f32()
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

/// Silero v6.2, run through ONNX Runtime on one inference thread.
#[derive(Debug)]
pub(crate) struct SileroVadV6 {
    session: Session,
    /// The recurrent state `[2, 1, 128]`, flattened.
    state: Vec<f32>,
    /// The last 64 samples of the previous frame.
    context: [f32; SILERO_CONTEXT],
    /// Whether the model's `sr` input is a rank-0 scalar.
    scalar_rate: bool,
}

impl SileroVadV6 {
    /// Loads the pinned `silero_vad.onnx`, tuned for one scoring thread.
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let environment = ort::init()
            .build()
            .context("the ONNX runtime could not start")?;
        let session = Session::builder(&environment)?
            .with_intra_threads(1)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .with_inter_threads(1)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .commit_from_file(path)
            .with_context(|| format!("silero model {} could not load", path.display()))?;
        let scalar_rate = session
            .inputs()
            .iter()
            .any(|input| input.name() == "sr" && scalar_shape(input.dtype()));
        Ok(Self {
            session,
            state: vec![0.0; SILERO_STATE],
            context: [0.0; SILERO_CONTEXT],
            scalar_rate,
        })
    }

    /// Scores one 512-sample frame, keeping the recurrent state moving.
    fn score(&mut self, frame: &[f32]) -> Result<f32> {
        if frame.len() != SILERO_FRAME_SAMPLES {
            bail!("silero scores {}-sample frames", SILERO_FRAME_SAMPLES);
        }
        let mut input = Vec::with_capacity(SILERO_CONTEXT + SILERO_FRAME_SAMPLES);
        input.extend_from_slice(&self.context);
        input.extend_from_slice(frame);
        let rate = if self.scalar_rate {
            Tensor::from_array((Shape::new([]), vec![SILERO_RATE]))?
        } else {
            Tensor::from_array((vec![1_usize], vec![SILERO_RATE]))?
        };
        let outputs = self.session.run(ort::inputs! {
            "input" => Tensor::from_array((vec![1_usize, input.len()], input))?,
            "state" => Tensor::from_array((vec![2_usize, 1, 128], self.state.clone()))?,
            "sr" => rate,
        })?;
        let (_, probability) = outputs
            .get("output")
            .context("the silero output tensor is missing")?
            .try_extract_tensor::<f32>()?;
        let probability = probability.first().copied().unwrap_or(0.0);
        let (_, state) = outputs
            .get("stateN")
            .context("the silero state tensor is missing")?
            .try_extract_tensor::<f32>()?;
        if state.len() == SILERO_STATE {
            self.state.copy_from_slice(state);
        }
        let tail = frame.len() - SILERO_CONTEXT;
        self.context.copy_from_slice(&frame[tail..]);
        Ok(probability.clamp(0.0, 1.0))
    }
}

impl VadDetector for SileroVadV6 {
    fn frame_samples(&self) -> usize {
        SILERO_FRAME_SAMPLES
    }

    /// A failed inference scores as silence: one dropped frame must never
    /// wedge the gate, and the next frame retries with the same state.
    fn predict(&mut self, frame: &[f32]) -> f32 {
        self.score(frame).unwrap_or_else(|error| {
            tracing::warn!(%error, "silero inference failed");
            0.0
        })
    }

    fn reset(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
    }
}

/// Whether an input's tensor shape has rank zero, so the sample rate is a
/// scalar instead of a one-element vector.
fn scalar_shape(dtype: &ValueType) -> bool {
    matches!(dtype, ValueType::Tensor { shape, .. } if shape.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A harmonic stack that reads as speech to the detector.
    fn speech(samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let time = index as f32 / 16_000.0;
                let syllable = (std::f32::consts::TAU * 4.0 * time).sin().abs();
                let voice = (std::f32::consts::TAU * 140.0 * time).sin() * 0.5
                    + (std::f32::consts::TAU * 280.0 * time).sin() * 0.3;
                voice * syllable * 0.3
            })
            .collect()
    }

    #[test]
    fn earshot_scores_frames_of_its_own_size() {
        let mut detector = EarshotVad::new();
        assert_eq!(detector.frame_samples(), EARSHOT_FRAME_SAMPLES);
        let voiced = detector.predict(&speech(EARSHOT_FRAME_SAMPLES));
        let silent = detector.predict(&[0.0; EARSHOT_FRAME_SAMPLES]);
        assert!(
            voiced > silent,
            "speech must score above silence: {voiced} vs {silent}"
        );
        // A frame of the wrong size scores zero instead of panicking.
        assert_eq!(detector.predict(&[0.0; EARSHOT_FRAME_SAMPLES - 1]), 0.0);
    }

    #[test]
    fn earshot_resets_to_a_clean_state() {
        let mut detector = EarshotVad::new();
        detector.predict(&speech(EARSHOT_FRAME_SAMPLES));
        detector.reset();
        let after_reset = detector.predict(&[0.0; EARSHOT_FRAME_SAMPLES]);
        let fresh = EarshotVad::new().predict(&[0.0; EARSHOT_FRAME_SAMPLES]);
        assert_eq!(after_reset, fresh, "a reset forgets the scored history");
    }

    #[test]
    fn a_scalar_shape_is_only_rank_zero() {
        use ort::value::Shape as TestShape;
        assert!(scalar_shape(&ValueType::Tensor {
            ty: ort::value::TensorElementType::Int64,
            shape: TestShape::new([]),
            dimension_symbols: ort::value::SymbolicDimensions::empty(0),
        }));
        assert!(!scalar_shape(&ValueType::Tensor {
            ty: ort::value::TensorElementType::Int64,
            shape: TestShape::new([1]),
            dimension_symbols: ort::value::SymbolicDimensions::empty(1),
        }));
    }
}
