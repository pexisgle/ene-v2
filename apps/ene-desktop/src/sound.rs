use anyhow::{Context, Result};
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::AudioOutput;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

type Signal = Arc<AtomicBool>;

pub(crate) struct Playback {
    stream: Option<cpal::Stream>,
    player: Arc<Mutex<Player>>,
    amplitude: Arc<AtomicU32>,
    pub companion: String,
    pub utterance: String,
}

struct Player {
    samples: VecDeque<f32>,
    phase: f64,
    rate: u32,
    ended: bool,
}

impl Playback {
    pub(crate) fn new() -> Self {
        Self {
            stream: None,
            player: Arc::new(Mutex::new(Player {
                samples: VecDeque::new(),
                phase: 0.0,
                rate: 24_000,
                ended: false,
            })),
            amplitude: Arc::new(AtomicU32::new(0)),
            companion: String::new(),
            utterance: String::new(),
        }
    }

    pub(crate) fn push(&mut self, packet: AudioOutput) -> Result<()> {
        if packet.stop {
            if packet.companion_id.is_empty() || packet.companion_id == self.companion {
                self.clear();
            }
            return Ok(());
        }
        if self.utterance != packet.utterance_id {
            self.clear();
            self.utterance = packet.utterance_id;
            self.companion = packet.companion_id;
        }
        if self.stream.is_none() {
            let device = cpal::default_host()
                .default_output_device()
                .context("no audio output device")?;
            let format = device.default_output_config()?;
            let config = format.config();
            let samples = self.player.clone();
            let amplitude = self.amplitude.clone();
            let stream = match format.sample_format() {
                SampleFormat::F32 => output::<f32>(&device, &config, samples, amplitude),
                SampleFormat::I16 => output::<i16>(&device, &config, samples, amplitude),
                SampleFormat::U16 => output::<u16>(&device, &config, samples, amplitude),
                _ => anyhow::bail!("unsupported output format"),
            }?;
            stream.play()?;
            self.stream = Some(stream);
        }
        if let Ok(mut player) = self.player.lock() {
            player.rate = packet.sample_rate;
            player.samples.extend(
                packet
                    .pcm
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|chunk| f32::from(i16::from_le_bytes(*chunk)) / 32768.0),
            );
            player.ended = packet.end;
            if player.samples.len() > (packet.sample_rate as usize * 300) {
                player.samples.clear();
            }
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        if let Ok(mut player) = self.player.lock() {
            player.samples.clear();
            player.phase = 0.0;
            player.ended = false;
        }
        self.utterance.clear();
        self.amplitude.store(0, Ordering::Relaxed);
    }

    pub(crate) fn rms(&self) -> f32 {
        f32::from_bits(self.amplitude.load(Ordering::Relaxed))
    }

    pub(crate) fn amplitude(&self) -> Arc<AtomicU32> {
        self.amplitude.clone()
    }
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    player: Arc<Mutex<Player>>,
    amplitude: Arc<AtomicU32>,
) -> Result<cpal::Stream, cpal::Error> {
    let channels = usize::from(config.channels);
    let rate = config.sample_rate;
    device.build_output_stream(
        *config,
        move |buffer: &mut [T], _| {
            let mut energy = 0.0;
            let count = buffer.len() / channels;
            let mut player = player.lock().ok();
            for frame in buffer.chunks_mut(channels) {
                let mut sample = 0.0;
                if let Some(player) = player.as_mut()
                    && let Some(&a) = player.samples.front()
                {
                    let b = player.samples.get(1).copied().unwrap_or(a);
                    sample = a + (b - a) * player.phase as f32;
                    player.phase += f64::from(player.rate) / f64::from(rate);
                    let consumed = (player.phase as usize).min(player.samples.len());
                    player.samples.drain(..consumed);
                    if player.samples.is_empty() {
                        player.phase = 0.0;
                    } else {
                        player.phase -= consumed as f64;
                    }
                }
                energy += sample * sample;
                frame.fill(sample.to_sample::<T>());
            }
            amplitude.store(
                ((energy / count.max(1) as f32).sqrt() * 5.0)
                    .min(1.0)
                    .to_bits(),
                Ordering::Relaxed,
            );
        },
        |_| {},
        None,
    )
}

pub(crate) struct Capture {
    _stream: cpal::Stream,
    pub held: Signal,
    pub automatic: Signal,
    pub diagnostic: Signal,
    cancelled: Signal,
    meter: Arc<AtomicU32>,
    segments: Arc<Mutex<VecDeque<Segment>>>,
}

pub(crate) enum Segment {
    Start {
        diagnostic: bool,
    },
    Audio {
        pcm: Vec<u8>,
        rate: u32,
        diagnostic: bool,
    },
}

struct Recorder {
    pcm: Vec<u8>,
    pre_roll: VecDeque<u8>,
    quiet: usize,
    onset: usize,
    diagnostic: bool,
}

impl Capture {
    pub(crate) fn open(far_amplitude: Arc<AtomicU32>) -> Result<Self> {
        let device = cpal::default_host()
            .default_input_device()
            .context("no microphone")?;
        let format = device.default_input_config()?;
        let config = format.config();
        let held = Arc::new(AtomicBool::new(false));
        let automatic = Arc::new(AtomicBool::new(false));
        let segments = Arc::new(Mutex::new(VecDeque::new()));
        let diagnostic = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let meter = Arc::new(AtomicU32::new(0));
        let make = CaptureSignals {
            held: held.clone(),
            automatic: automatic.clone(),
            diagnostic: diagnostic.clone(),
            cancelled: cancelled.clone(),
            far_amplitude,
            meter: meter.clone(),
            segments: segments.clone(),
        };
        let stream = match format.sample_format() {
            SampleFormat::F32 => input::<f32>(&device, &config, make),
            SampleFormat::I16 => input::<i16>(&device, &config, make),
            SampleFormat::U16 => input::<u16>(&device, &config, make),
            _ => anyhow::bail!("unsupported microphone format"),
        }?;
        stream.play()?;
        Ok(Self {
            _stream: stream,
            held,
            automatic,
            diagnostic,
            cancelled,
            meter,
            segments,
        })
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.held.store(false, Ordering::Relaxed);
    }

    pub(crate) fn level(&self) -> u32 {
        self.meter.load(Ordering::Relaxed)
    }

    pub(crate) fn take(&self) -> Vec<Segment> {
        self.segments
            .lock()
            .map(|mut segments| segments.drain(..).collect())
            .unwrap_or_default()
    }
}

struct CaptureSignals {
    held: Signal,
    automatic: Signal,
    diagnostic: Signal,
    cancelled: Signal,
    far_amplitude: Arc<AtomicU32>,
    meter: Arc<AtomicU32>,
    segments: Arc<Mutex<VecDeque<Segment>>>,
}

fn input<T: SizedSample>(
    device: &cpal::Device,
    config: &StreamConfig,
    signals: CaptureSignals,
) -> Result<cpal::Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let CaptureSignals {
        held,
        automatic,
        diagnostic,
        cancelled,
        far_amplitude,
        meter,
        segments,
    } = signals;
    let channels = usize::from(config.channels);
    let rate = config.sample_rate;
    let pre_roll_cap = rate as usize; // 500 ms of mono 16-bit PCM (2 bytes/sample)
    let mut recorder = Recorder {
        pcm: Vec::new(),
        pre_roll: VecDeque::with_capacity(pre_roll_cap),
        quiet: 0,
        onset: 0,
        diagnostic: false,
    };
    device.build_input_stream(
        *config,
        move |buffer: &[T], _| {
            if cancelled.swap(false, Ordering::Relaxed) {
                recorder.pcm.clear();
                recorder.pre_roll.clear();
                recorder.quiet = 0;
                recorder.onset = 0;
                return;
            }
            let frames = buffer.chunks_exact(channels);
            let frame_count = frames.len().max(1);
            let mut sum_sq = 0.0_f32;
            let mut chunk_pcm = Vec::with_capacity(frame_count * 2);
            for frame in frames {
                let sample = frame
                    .iter()
                    .map(|sample| (*sample).to_sample::<f32>())
                    .sum::<f32>()
                    / channels as f32;
                sum_sq += sample * sample;
                chunk_pcm
                    .extend(((sample * 32767.0).clamp(-32768.0, 32767.0) as i16).to_le_bytes());
            }
            let near_rms = (sum_sq / frame_count as f32).sqrt();
            meter.store(
                (near_rms.clamp(0., 1.) * 100.).round() as u32,
                Ordering::Relaxed,
            );
            let far_rms = f32::from_bits(far_amplitude.load(Ordering::Relaxed)) / 5.0;
            let voice = if far_rms > 0.008 {
                // Far-end playback active: require strong near-end barge-in to avoid TTS self-interruption.
                near_rms > far_rms * 1.8 && near_rms > 0.06
            } else {
                near_rms > 0.015
            };
            let auto = automatic.load(Ordering::Relaxed);
            let manual = held.load(Ordering::Relaxed);
            if !manual && !auto && recorder.pcm.is_empty() {
                recorder.onset = 0;
                recorder.pre_roll.clear();
                return;
            }
            if voice {
                recorder.quiet = 0;
                recorder.onset = recorder.onset.saturating_add(1);
            } else {
                recorder.quiet += frame_count;
                if recorder.pcm.is_empty() {
                    recorder.onset = 0;
                }
            }
            let auto_active = if recorder.pcm.is_empty() {
                auto && voice && recorder.onset >= 3
            } else {
                auto && (voice || recorder.quiet < rate as usize / 2)
            };
            let recording = manual || auto_active;
            if recording && recorder.pcm.len() < 3 * 1024 * 1024 {
                if recorder.pcm.is_empty() {
                    if let Ok(mut queue) = segments.lock() {
                        recorder.diagnostic = diagnostic.load(Ordering::Relaxed);
                        queue.push_back(Segment::Start {
                            diagnostic: recorder.diagnostic,
                        });
                    }
                    if !manual && !recorder.pre_roll.is_empty() {
                        let (a, b) = recorder.pre_roll.as_slices();
                        recorder.pcm.extend_from_slice(a);
                        recorder.pcm.extend_from_slice(b);
                        recorder.pre_roll.clear();
                    }
                }
                recorder.pcm.extend_from_slice(&chunk_pcm);
            } else if !recorder.pcm.is_empty() {
                let pcm = std::mem::take(&mut recorder.pcm);
                recorder.onset = 0;
                recorder.quiet = 0;
                if pcm.len() >= rate as usize / 5
                    && let Ok(mut queue) = segments.lock()
                {
                    if queue.len() > 8 {
                        queue.pop_front();
                    }
                    queue.push_back(Segment::Audio {
                        pcm,
                        rate,
                        diagnostic: recorder.diagnostic,
                    });
                }
            } else if auto {
                recorder.pre_roll.extend(&chunk_pcm);
                if recorder.pre_roll.len() > pre_roll_cap {
                    let excess = recorder.pre_roll.len() - pre_roll_cap;
                    recorder.pre_roll.drain(..excess);
                }
            }
        },
        |_| {},
        None,
    )
}
