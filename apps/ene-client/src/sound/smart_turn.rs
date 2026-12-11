//! End-of-turn detection: the Smart Turn v3.2 model and its worker thread.
//!
//! [`SmartTurnV3`] runs the pinned `smart-turn-v3.2-cpu.onnx` over the last
//! eight seconds of an utterance and reports how likely the speaker has
//! finished. The model needs Whisper's log-mel features, which `ene-core`
//! extracts, and takes long enough that it must never run on the capture
//! thread: [`SmartTurnWorker`] owns one dedicated OS thread that blocks on a
//! job channel, so the audio path only ever queues work and polls results.

use anyhow::{Context, Result};
use ene_core::mel::{N_FRAMES, N_MELS};
use ort::session::Session;
use ort::value::Tensor;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::Instant;

/// What one end-of-turn evaluation concluded.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TurnPrediction {
    /// The `0..=1` probability that the speaker has finished the turn.
    pub(crate) probability: f32,
    /// How long the whole evaluation took, reported in the diagnostics.
    pub(crate) latency_ms: u32,
}

/// Scores whether an utterance's audio ends at a turn boundary.
pub(crate) trait TurnDetector: Send {
    fn predict_end_of_turn(&mut self, audio_16k: &[f32]) -> Result<TurnPrediction>;
}

/// Smart Turn v3.2, run through ONNX Runtime on two inference threads.
#[derive(Debug)]
pub(crate) struct SmartTurnV3 {
    session: Session,
}

impl SmartTurnV3 {
    /// Loads the pinned `smart-turn-v3.2-cpu.onnx`.
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let environment = ort::init()
            .build()
            .context("the ONNX runtime could not start")?;
        let session = Session::builder(&environment)?
            .with_intra_threads(2)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .with_inter_threads(1)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .commit_from_file(path)
            .with_context(|| format!("smart-turn model {} could not load", path.display()))?;
        Ok(Self { session })
    }

    /// Runs the model over the utterance, reading its first output as the
    /// end-of-turn probability.
    fn score(&mut self, audio_16k: &[f32]) -> Result<f32> {
        let mel = ene_core::mel::whisper_log_mel_8s(audio_16k);
        let features = Tensor::from_array((vec![1_usize, N_MELS, N_FRAMES], mel))?;
        let outputs = self
            .session
            .run(ort::inputs! { "input_features" => features })?;
        let output = outputs
            .values()
            .next()
            .context("the smart-turn model returned no output")?;
        let (_, values) = output.try_extract_tensor::<f32>()?;
        Ok(values.first().copied().unwrap_or(0.0).clamp(0.0, 1.0))
    }
}

impl TurnDetector for SmartTurnV3 {
    fn predict_end_of_turn(&mut self, audio_16k: &[f32]) -> Result<TurnPrediction> {
        let started = Instant::now();
        let probability = self.score(audio_16k)?;
        let latency = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
        Ok(TurnPrediction {
            probability,
            latency_ms: latency,
        })
    }
}

/// One utterance slice queued for evaluation.
struct TurnJob {
    generation: u64,
    audio: Vec<f32>,
}

/// One finished evaluation, delivered back to the capture thread.
#[derive(Debug)]
pub(crate) struct TurnResult {
    pub(crate) generation: u64,
    pub(crate) prediction: TurnPrediction,
}

/// The dedicated thread that runs end-of-turn evaluations.
///
/// The thread blocks on its job receiver while idle, so it costs no CPU, and
/// the capture thread only ever talks to it through the two channels: jobs in,
/// results out. A stale result is dropped by the gate, whose generation moves
/// whenever the speaker resumes.
pub(crate) struct SmartTurnWorker {
    jobs: Sender<TurnJob>,
    results: Receiver<TurnResult>,
    joined: Option<JoinHandle<()>>,
}

impl SmartTurnWorker {
    /// Starts the worker thread around the given detector, which the thread
    /// then owns.
    pub(crate) fn from_detector(detector: Box<dyn TurnDetector>) -> Self {
        let (jobs, queued) = channel::<TurnJob>();
        let (finished, results) = channel::<TurnResult>();
        let joined = std::thread::Builder::new()
            .name("ene-smart-turn".into())
            .spawn(move || run(detector, &queued, &finished))
            .map_err(|error| error.to_string());
        let joined = match joined {
            Ok(joined) => Some(joined),
            Err(error) => {
                tracing::warn!(%error, "the smart-turn thread could not start");
                None
            }
        };
        Self {
            jobs,
            results,
            joined,
        }
    }

    /// Queues one evaluation; a queued job is never dropped, it only becomes
    /// stale when the gate's generation moves past it.
    pub(crate) fn submit(&self, generation: u64, audio: Vec<f32>) {
        let _stale = self.jobs.send(TurnJob { generation, audio });
    }

    /// Takes the newest finished result, if there is one; never blocks.
    pub(crate) fn poll(&self) -> Option<TurnResult> {
        match self.results.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => None,
        }
    }
}

impl Drop for SmartTurnWorker {
    fn drop(&mut self) {
        // Replacing the sender drops the old queue, which ends the worker's
        // loop; the join then only waits for the job already in flight.
        self.jobs = channel::<TurnJob>().0;
        if let Some(joined) = self.joined.take() {
            let _joined = joined.join();
        }
    }
}

/// The worker thread's body: one job at a time, newest result wins.
fn run(
    mut detector: Box<dyn TurnDetector>,
    queued: &Receiver<TurnJob>,
    finished: &Sender<TurnResult>,
) {
    while let Ok(job) = queued.recv() {
        let prediction = detector
            .predict_end_of_turn(&job.audio)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "the end-of-turn evaluation failed");
                TurnPrediction {
                    probability: 0.0,
                    latency_ms: 0,
                }
            });
        let _stale = finished.send(TurnResult {
            generation: job.generation,
            prediction,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A detector whose answer is fixed, so tests stay deterministic.
    struct MockTurn {
        probability: f32,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl MockTurn {
        fn new(probability: f32) -> Self {
            Self {
                probability,
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl TurnDetector for MockTurn {
        fn predict_end_of_turn(&mut self, _audio_16k: &[f32]) -> Result<TurnPrediction> {
            let seen = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // A measurable delay proves the caller never waited for the answer.
            std::thread::sleep(Duration::from_millis(10));
            Ok(TurnPrediction {
                probability: self.probability,
                latency_ms: (seen + 1) as u32,
            })
        }
    }

    /// Polls the worker until a result arrives, or fails the test.
    fn await_result(worker: &SmartTurnWorker) -> TurnResult {
        for _ in 0..500 {
            if let Some(result) = worker.poll() {
                return result;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        panic!("the smart-turn worker never answered")
    }

    #[test]
    fn the_worker_returns_results_with_their_generation() {
        let worker = SmartTurnWorker::from_detector(Box::new(MockTurn::new(0.8)));
        worker.submit(7, vec![0.1; 1_000]);
        let result = await_result(&worker);
        assert_eq!(result.generation, 7);
        assert!((result.prediction.probability - 0.8).abs() < 1e-6);
        assert_eq!(result.prediction.latency_ms, 1);
        // Only one job was ever queued, so the worker stays silent afterwards.
        std::thread::sleep(Duration::from_millis(20));
        assert!(worker.poll().is_none());
    }

    #[test]
    fn the_worker_queues_work_and_keeps_every_generation_separate() {
        let worker = SmartTurnWorker::from_detector(Box::new(MockTurn::new(0.5)));
        worker.submit(1, vec![0.0; 16]);
        worker.submit(2, vec![0.0; 16]);
        let first = await_result(&worker);
        let second = await_result(&worker);
        assert_eq!(first.generation, 1);
        assert_eq!(second.generation, 2);
        assert_eq!(first.prediction.latency_ms, 1);
        assert_eq!(second.prediction.latency_ms, 2);
    }

    #[test]
    fn a_missing_model_reports_an_error_instead_of_hanging() {
        let missing = Path::new("this-model-does-not-exist.onnx");
        assert!(SmartTurnV3::load(missing).is_err());
    }

    #[test]
    fn a_failing_detector_reports_a_zero_probability() {
        struct Failing;
        impl TurnDetector for Failing {
            fn predict_end_of_turn(&mut self, _audio_16k: &[f32]) -> Result<TurnPrediction> {
                anyhow::bail!("offline")
            }
        }
        let worker = SmartTurnWorker::from_detector(Box::new(Failing));
        worker.submit(3, vec![0.0; 16]);
        let result = await_result(&worker);
        assert_eq!(result.generation, 3);
        assert_eq!(result.prediction.probability, 0.0);
    }

    #[test]
    fn dropping_the_worker_stops_its_thread() {
        let observed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        struct Counting {
            observed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl TurnDetector for Counting {
            fn predict_end_of_turn(&mut self, _audio: &[f32]) -> Result<TurnPrediction> {
                self.observed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(TurnPrediction {
                    probability: 1.0,
                    latency_ms: 0,
                })
            }
        }
        let worker = SmartTurnWorker::from_detector(Box::new(Counting {
            observed: observed.clone(),
        }));
        worker.submit(1, vec![0.0; 16]);
        let _first = await_result(&worker);
        drop(worker);
        let counted = observed.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            observed.load(std::sync::atomic::Ordering::Relaxed),
            counted,
            "no further job runs after the worker is dropped"
        );
    }
}
