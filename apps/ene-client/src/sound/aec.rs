//! Acoustic echo cancellation: WebRTC AEC3 and the far-end reference bus.
//!
//! `sonora-aec3` is a port of WebRTC's AEC3, which works on 64-sample blocks
//! (4 ms at 16 kHz) of `i16`-scaled `f32` samples. [`EchoCanceller`] hides both
//! details: callers hand it arbitrary slices of 16 kHz mono audio in their
//! native `[-1, 1]` scale, and the sub-block leftovers of every slice wait for
//! the next one, so no sample is dropped or duplicated at a chunk boundary.
//!
//! [`FarEndBus`] carries the speaker's rendered audio from the output callback
//! to the capture worker: the callback only pushes samples into a lock-free
//! ring, and the worker takes whatever a fresh output stream published.

use ene_rpc::pcm::VOICE_RATE;
use rtrb::Consumer;
use sonora_aec3::block::Block;
use sonora_aec3::block_processor::BlockProcessor;
use sonora_aec3::common::BLOCK_SIZE;
use sonora_aec3::config::EchoCanceller3Config;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// The scale sonora-aec3 works in: WebRTC keeps `f32` samples in the `i16`
/// range, so `[-1, 1]` audio is multiplied in and divided out at this boundary.
const PCM_SCALE: f32 = 32768.0;

/// The far-end reference shared by the playback and capture workers.
///
/// The playback worker publishes a fresh render stream whenever the output
/// device (re)opens, and marks a reset whenever the queued audio is cleared.
/// The capture worker polls the generation, so the mutex is touched only when
/// a new stream is actually waiting, never inside an audio callback.
#[derive(Clone, Debug)]
pub(crate) struct FarEndBus {
    inner: Arc<FarEndShared>,
}

/// The state every `FarEndBus` clone shares.
struct FarEndShared {
    /// Bumped whenever a fresh render stream is published.
    generation: AtomicU64,
    /// The newest render stream, waiting for the capture worker to take it.
    latest: Mutex<Option<RenderStream>>,
    /// Set when playback was cleared, so stale render audio is dropped.
    reset: AtomicBool,
}

/// One published speaker stream: its rate and its rendered samples.
struct RenderStream {
    rate: u32,
    consumer: Consumer<f32>,
}

impl fmt::Debug for FarEndShared {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FarEndShared")
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .field(
                "published",
                &self.latest.lock().is_ok_and(|latest| latest.is_some()),
            )
            .field("reset", &self.reset.load(Ordering::Relaxed))
            .finish()
    }
}

impl FarEndBus {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(FarEndShared {
                generation: AtomicU64::new(0),
                latest: Mutex::new(None),
                reset: AtomicBool::new(false),
            }),
        }
    }

    /// Publishes a fresh render stream, replacing one that was never taken.
    pub(crate) fn publish(&self, rate: u32, consumer: Consumer<f32>) {
        if let Ok(mut latest) = self.inner.latest.lock() {
            *latest = Some(RenderStream { rate, consumer });
            // The generation moves only once the stream is in place, so the
            // worker never takes a new number with the old stream still queued.
            self.inner.generation.fetch_add(1, Ordering::Release);
        }
    }

    /// The generation of the published stream, so each one is taken only once.
    pub(crate) fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// Takes the published stream, leaving the bus empty for the next one.
    pub(crate) fn take(&self) -> Option<(u32, Consumer<f32>)> {
        self.inner
            .latest
            .lock()
            .ok()
            .and_then(|mut latest| latest.take().map(|stream| (stream.rate, stream.consumer)))
    }

    /// Marks the playing audio as cleared, so the reference is dropped too.
    pub(crate) fn mark_reset(&self) {
        self.inner.reset.store(true, Ordering::Release);
    }

    /// Consumes the reset mark.
    pub(crate) fn take_reset(&self) -> bool {
        self.inner.reset.swap(false, Ordering::Acquire)
    }
}

impl Default for FarEndBus {
    fn default() -> Self {
        Self::new()
    }
}

/// WebRTC AEC3 for 16 kHz mono, wrapped for arbitrary chunk sizes.
pub(crate) struct EchoCanceller {
    processor: BlockProcessor,
    /// Sub-block render leftovers, waiting for the next chunk in AEC3's scale.
    render_pending: VecDeque<f32>,
    /// Sub-block capture leftovers, the same.
    capture_pending: VecDeque<f32>,
    /// Scratch blocks, so the steady state allocates nothing but the output.
    render_block: Block,
    capture_block: Block,
}

impl fmt::Debug for EchoCanceller {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EchoCanceller")
            .field("processor", &self.processor)
            .field("render_pending", &self.render_pending.len())
            .field("capture_pending", &self.capture_pending.len())
            .finish()
    }
}

impl EchoCanceller {
    pub(crate) fn new() -> Self {
        Self {
            processor: BlockProcessor::new(&configuration(), VOICE_RATE as usize, 1, 1),
            render_pending: VecDeque::new(),
            capture_pending: VecDeque::new(),
            render_block: Block::new(1, 1),
            capture_block: Block::new(1, 1),
        }
    }

    /// Starts over: a cleared speaker or a moved microphone invalidates the
    /// adapted filter, and the framing buffers must not leak old samples in.
    pub(crate) fn reset(&mut self) {
        self.processor = BlockProcessor::new(&configuration(), VOICE_RATE as usize, 1, 1);
        self.render_pending.clear();
        self.capture_pending.clear();
    }

    /// Runs AEC3's render analysis over what the speaker has played.
    pub(crate) fn feed_render(&mut self, samples_16k: &[f32]) {
        self.render_pending
            .extend(samples_16k.iter().map(|&sample| sample * PCM_SCALE));
        while self.render_pending.len() >= BLOCK_SIZE {
            fill_block(&mut self.render_block, &mut self.render_pending);
            self.processor.buffer_render(&self.render_block);
        }
    }

    /// Removes the speaker's echo from the microphone's samples, returning
    /// every sample whose block is complete; the rest wait for the next chunk.
    pub(crate) fn process_capture(&mut self, samples_16k: &[f32]) -> Vec<f32> {
        self.capture_pending
            .extend(samples_16k.iter().map(|&sample| sample * PCM_SCALE));
        let mut cleaned = Vec::with_capacity(self.capture_pending.len() / BLOCK_SIZE * BLOCK_SIZE);
        while self.capture_pending.len() >= BLOCK_SIZE {
            fill_block(&mut self.capture_block, &mut self.capture_pending);
            self.processor
                .process_capture(false, false, None, &mut self.capture_block);
            cleaned.extend(
                self.capture_block
                    .view(0, 0)
                    .iter()
                    .map(|&sample| sample / PCM_SCALE),
            );
        }
        cleaned
    }
}

impl Default for EchoCanceller {
    fn default() -> Self {
        Self::new()
    }
}

/// AEC3's upstream defaults, clamped the way the port expects them to be.
fn configuration() -> EchoCanceller3Config {
    let mut config = EchoCanceller3Config::default();
    let _clamped = config.validate();
    config
}

/// Moves one 64-sample block out of a pending queue into `block`.
fn fill_block(block: &mut Block, pending: &mut VecDeque<f32>) {
    for (slot, sample) in block
        .view_mut(0, 0)
        .iter_mut()
        .zip(pending.drain(..BLOCK_SIZE))
    {
        *slot = sample;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::RingBuffer;

    /// Speech-like audio: harmonics of a 220 Hz voice with a syllable
    /// envelope, so the delay estimator has real structure to lock onto.
    fn speech(index: usize) -> f32 {
        let time = index as f32 / VOICE_RATE as f32;
        let envelope = (std::f32::consts::PI * 2.0 * time).sin().max(0.0) * 0.6 + 0.2;
        let source = (std::f32::consts::TAU * 220.0 * time).sin() * 0.5
            + (std::f32::consts::TAU * 440.0 * time).sin() * 0.3
            + (std::f32::consts::TAU * 880.0 * time).sin() * 0.2;
        source * envelope
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len().max(1) as f32)
            .sqrt()
    }

    #[test]
    fn aec3_attenuates_simulated_echo() {
        // The delay estimator needs a few seconds of structured audio and a
        // delay it can lock onto before the adaptive filter cancels the echo.
        let total = VOICE_RATE as usize * 6; // 6 s of far-end speech.
        let delay = 16 * BLOCK_SIZE; // 64 ms of acoustic path, block aligned.
        let gain = 0.5;
        let render: Vec<f32> = (0..total).map(speech).collect();
        let echo: Vec<f32> = (0..total)
            .map(|index| {
                if index < delay {
                    0.0
                } else {
                    render[index - delay] * gain
                }
            })
            .collect();
        let mut aec = EchoCanceller::new();
        let mut cleaned = Vec::new();
        for start in (0..total).step_by(512) {
            let end = (start + 512).min(total);
            aec.feed_render(&render[start..end]);
            cleaned.extend(aec.process_capture(&echo[start..end]));
        }
        // The canceller holds back sub-block leftovers, so the comparison
        // covers whatever both streams share of the settled second half.
        let settled = (total - delay).max(VOICE_RATE as usize);
        assert!(
            settled.is_multiple_of(BLOCK_SIZE),
            "the window ends on a block"
        );
        let echo_tail = &echo[settled..];
        let tail_end = (settled + echo_tail.len()).min(cleaned.len());
        let cleaned_tail = &cleaned[settled..tail_end];
        let ratio = rms(cleaned_tail) / rms(echo_tail).max(1e-9);
        assert!(
            ratio < 0.5,
            "the echo must be attenuated once AEC3 converged: {ratio}"
        );
    }

    #[test]
    fn aec3_preserves_near_end_speech_when_far_end_is_silent() {
        let total = VOICE_RATE as usize; // 1 s of near-end speech.
        let mut aec = EchoCanceller::new();
        let mut cleaned = Vec::new();
        for start in (0..total).step_by(256) {
            let end = (start + 256).min(total);
            let near: Vec<f32> = (start..end).map(speech).collect();
            aec.feed_render(&vec![0.0; end - start]);
            cleaned.extend(aec.process_capture(&near));
        }
        let near: Vec<f32> = (0..total).map(speech).collect();
        let kept = &cleaned[..cleaned.len().min(total)];
        let compared = &near[..kept.len()];
        let ratio = rms(kept) / rms(compared).max(1e-9);
        assert!(
            ratio > 0.7,
            "silent render must not crush the near end: {ratio}"
        );
    }

    #[test]
    fn aec3_handles_arbitrary_chunk_sizes_and_reset() {
        // The same render and echo streams, cut differently, must reach AEC3 as
        // the same blocks: nothing is dropped or duplicated at a boundary.
        let total = BLOCK_SIZE * 100;
        let delay = VOICE_RATE as usize / 50;
        let render: Vec<f32> = (0..total).map(speech).collect();
        let echo: Vec<f32> = (0..total)
            .map(|index| {
                if index < delay {
                    0.0
                } else {
                    render[index - delay] * 0.5
                }
            })
            .collect();
        let run = |chunk_sizes: &[usize]| -> Vec<f32> {
            let mut aec = EchoCanceller::new();
            let mut cleaned = Vec::new();
            let mut start = 0;
            let mut chunk = 0;
            while start < total {
                let size = chunk_sizes[chunk % chunk_sizes.len()];
                let end = (start + size).min(total);
                aec.feed_render(&render[start..end]);
                cleaned.extend(aec.process_capture(&echo[start..end]));
                start = end;
                chunk += 1;
            }
            cleaned
        };
        let blocked = run(&[BLOCK_SIZE]);
        let chunked = run(&[73, 256, 512]);
        assert_eq!(blocked.len(), total, "a whole number of blocks comes out");
        assert_eq!(chunked.len(), total, "arbitrary chunks keep every sample");
        assert_eq!(blocked, chunked, "the chunking must not matter");

        // A reset drops the sub-block leftovers along with the adapted filter.
        let mut aec = EchoCanceller::new();
        assert!(matches!(
            aec.process_capture(&[0.25; BLOCK_SIZE - 1]).as_slice(),
            []
        ));
        aec.reset();
        let cleaned = aec.process_capture(&[0.0; BLOCK_SIZE]);
        assert_eq!(cleaned.len(), BLOCK_SIZE);
        assert!(
            cleaned.iter().all(|&sample| sample == 0.0),
            "the samples buffered before the reset are gone"
        );
    }

    #[test]
    fn the_far_end_bus_hands_each_published_stream_to_one_taker() {
        let bus = FarEndBus::new();
        assert_eq!(bus.generation(), 0);
        assert!(bus.take().is_none());
        assert!(!bus.take_reset());

        let (mut first_producer, first_consumer) = RingBuffer::new(16);
        let _pushed = first_producer.push(0.5);
        bus.publish(48_000, first_consumer);
        assert_eq!(bus.generation(), 1);
        let Some((rate, mut consumer)) = bus.take() else {
            panic!("the published stream must be waiting")
        };
        assert_eq!(rate, 48_000);
        assert_eq!(consumer.pop().ok(), Some(0.5));
        assert!(bus.take().is_none(), "each stream is taken only once");

        bus.mark_reset();
        assert!(bus.take_reset());
        assert!(!bus.take_reset(), "the reset mark is consumed once");
    }
}
