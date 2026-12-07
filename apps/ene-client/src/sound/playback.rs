//! Speaker playback: wire-rate resampling, the output stream and lip sync.

use super::{Amplitude, FarEndBus, LIP_GAIN};
use crate::network::Update;
use crate::overlay::core::frame::AvatarFrameState;
use anyhow::{Context, Result};
use cpal::{
    FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use ene_rpc::AudioOutput;
use ene_rpc::pcm::{StreamingResampler, WIRE_RATE, decode};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::Duration,
};
use tokio::sync::mpsc as updates_channel;

/// Longest audio the ring keeps queued, so a stalled device cannot grow without
/// bound. It is allocated once, per output stream.
const MAX_QUEUED_SECONDS: usize = 30;
/// How much of the far-end reference the ring keeps: the echo canceller learns
/// from what the speaker rendered, and a capture worker that stalls for longer
/// than this loses the oldest reference rather than its own timeline.
const FAR_REFERENCE_SECONDS: usize = 1;
/// How often the playback thread looks for a drained utterance while it speaks.
const ACTIVE_POLL: Duration = Duration::from_millis(60);
/// The same, while nothing is playing, so an idle thread costs nothing.
const IDLE_POLL: Duration = Duration::from_millis(250);

/// The flags the producer and the output callback exchange without a lock.
#[derive(Default)]
struct Shared {
    /// Set when everything queued at `target` must be dropped unplayed.
    flush: AtomicBool,
    /// How many samples had been queued when the flush was requested.
    target: AtomicU64,
    /// Set when the packet marked the utterance over.
    ended: AtomicBool,
    /// Set by the callback when the device reported a failure.
    failed: AtomicBool,
    /// Set by the callback once an ended utterance has fully played.
    drained: AtomicBool,
}

pub(crate) struct Playback {
    stream: Option<cpal::Stream>,
    producer: Option<Producer<f32>>,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
    filter: Option<StreamingResampler>,
    /// The far-end reference the capture worker learns the echo path from.
    far_end: FarEndBus,
    /// Samples handed to the ring, so a flush can name how many to discard.
    queued: u64,
    /// Set once per overflow so a stall logs a single warning.
    starved: bool,
    pub companion: String,
    pub utterance: String,
    interrupted: String,
}

impl Playback {
    pub(crate) fn new(frame: Arc<AvatarFrameState>, far_end: FarEndBus) -> Self {
        Self {
            stream: None,
            producer: None,
            shared: Arc::new(Shared::default()),
            frame,
            filter: None,
            far_end,
            queued: 0,
            starved: false,
            companion: String::new(),
            utterance: String::new(),
            interrupted: String::new(),
        }
    }

    pub(crate) fn push(&mut self, packet: &AudioOutput) -> Result<()> {
        if packet.stop {
            if packet.utterance_id.is_empty() {
                if packet.companion_id.is_empty() || packet.companion_id == self.companion {
                    self.interrupt();
                }
            } else {
                // The stop may precede the first samples or arrive after a replacement.
                self.interrupted.clone_from(&packet.utterance_id);
                if self.utterance == packet.utterance_id {
                    self.clear();
                }
            }
            return Ok(());
        }
        if !self.interrupted.is_empty() && self.interrupted == packet.utterance_id {
            return Ok(());
        }
        if self.utterance != packet.utterance_id {
            self.clear();
            self.begin(&packet.companion_id, &packet.utterance_id);
        }
        if let Err(error) = self.ensure_stream() {
            // Nothing will play, so let go of the utterance rather than show it
            // as speaking; the rest of its packets are skipped.
            self.interrupted.clone_from(&packet.utterance_id);
            self.clear();
            return Err(error);
        }
        self.shared.drained.store(false, Ordering::Relaxed);
        let decoded = decode(&packet.pcm);
        let samples = match self.filter.as_mut() {
            Some(filter) => filter.push(&decoded)?,
            None => decoded,
        };
        self.enqueue(&samples);
        if packet.end {
            let tail = match self.filter.as_mut() {
                Some(filter) => filter.finish()?,
                None => Vec::new(),
            };
            self.enqueue(&tail);
            self.shared.ended.store(true, Ordering::Release);
        }
        self.frame.set_playing(true);
        Ok(())
    }

    fn begin(&mut self, companion: &str, utterance: &str) {
        self.companion = companion.to_owned();
        self.utterance = utterance.to_owned();
        self.frame.set_speaker(companion);
    }

    /// Queues decoded samples, dropping the newest when the device has stalled.
    fn enqueue(&mut self, samples: &[f32]) {
        let Some(producer) = self.producer.as_mut() else {
            return;
        };
        for &sample in samples {
            if producer.push(sample).is_err() {
                if !self.starved {
                    self.starved = true;
                    tracing::warn!("the audio output fell behind; dropping samples");
                }
                return;
            }
            self.queued += 1;
        }
    }

    /// Opens the output stream, replacing one the device reported as failed.
    fn ensure_stream(&mut self) -> Result<()> {
        if self.shared.failed.swap(false, Ordering::Relaxed) {
            tracing::warn!("reopening the audio output after a device error");
            // The stream goes first so its callback releases the ring.
            self.stream = None;
            self.producer = None;
        }
        if self.stream.is_some() {
            return Ok(());
        }
        let device = cpal::default_host()
            .default_output_device()
            .context("no audio output device")?;
        let format = device.default_output_config()?;
        let config = format.config();
        let rate = config.sample_rate;
        let filter = (rate != WIRE_RATE)
            .then(|| StreamingResampler::new(WIRE_RATE, rate))
            .transpose()?;
        self.shared.flush.store(false, Ordering::Relaxed);
        self.shared.target.store(0, Ordering::Relaxed);
        self.shared.ended.store(false, Ordering::Relaxed);
        self.queued = 0;
        self.starved = false;
        let (producer, consumer) = RingBuffer::new(rate as usize * MAX_QUEUED_SECONDS);
        // The echo canceller's reference: a lock-free ring the output callback
        // fills with the samples it actually renders, one second deep.
        let (far_producer, far_consumer) = RingBuffer::new(rate as usize * FAR_REFERENCE_SECONDS);
        self.far_end.publish(rate, far_consumer);
        let stream = build(
            &device,
            &config,
            format.sample_format(),
            OutputRings {
                speaker: consumer,
                far: far_producer,
            },
            Arc::clone(&self.shared),
            Arc::clone(&self.frame),
        )?;
        stream.play()?;
        self.filter = filter;
        self.producer = Some(producer);
        self.stream = Some(stream);
        Ok(())
    }

    /// Lets go of an utterance whose audio has fully played, reporting whether
    /// it did so the caller can redraw.
    pub(crate) fn settle(&mut self) -> bool {
        if self.utterance.is_empty() || !self.shared.drained.swap(false, Ordering::Acquire) {
            return false;
        }
        self.utterance.clear();
        self.companion.clear();
        self.frame.set_speaker("");
        true
    }

    pub(crate) fn interrupt(&mut self) {
        if !self.utterance.is_empty() {
            self.interrupted.clone_from(&self.utterance);
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        // Asks the callback to drop what it has queued but not played yet.
        self.shared.target.store(self.queued, Ordering::Relaxed);
        self.shared.flush.store(true, Ordering::Release);
        self.shared.ended.store(false, Ordering::Relaxed);
        // The cleared audio never reaches the room, so the echo canceller must
        // not keep hunting the echo of a reply that was dropped.
        self.far_end.mark_reset();
        self.starved = false;
        self.frame.set_speaker("");
        if let Some(filter) = self.filter.as_mut() {
            filter.reset();
        }
        self.utterance.clear();
        self.companion.clear();
    }
}

/// What the UI asks the playback thread to do.
enum Command {
    /// Opens the output device before the first packet of a reply arrives.
    Warm,
    Push(Box<AudioOutput>),
    Interrupt,
    Clear,
    SetSpeaker(bool),
    Shutdown,
}

/// The playback state the UI thread reads without waiting for the device.
#[derive(Debug)]
struct Ui {
    /// True while an utterance has audio queued or playing.
    speaking: AtomicBool,
    /// Mirrors the persisted speaker switch.
    speaker: AtomicBool,
    /// The companion whose reply is playing, so another device can take over.
    companion: Mutex<String>,
}

/// The one end of the command channel: the thread is told to stop once the last
/// handle is gone.
struct Commands(mpsc::Sender<Command>);

impl Drop for Commands {
    fn drop(&mut self) {
        let _sent = self.0.send(Command::Shutdown);
    }
}

/// Hands playback work to the thread that owns the output device.
///
/// `cpal::Stream` is not `Send` on every platform, so the stream, the resampler
/// and the queued audio all stay on one dedicated thread. The UI thread only
/// sends commands and reads the shared flags, which keeps every packet of a
/// reply off the render loop.
#[derive(Clone)]
pub(crate) struct PlaybackHandle {
    commands: Arc<Commands>,
    shared: Arc<Ui>,
    frame: Arc<AvatarFrameState>,
    far_end: FarEndBus,
}

impl PlaybackHandle {
    /// Starts the playback thread. `updates` carries state transitions only.
    pub(crate) fn spawn(
        frame: Arc<AvatarFrameState>,
        speaker: bool,
        updates: updates_channel::Sender<Update>,
    ) -> Self {
        let (commands, incoming) = mpsc::channel();
        let shared = Arc::new(Ui {
            speaking: AtomicBool::new(false),
            speaker: AtomicBool::new(speaker),
            companion: Mutex::new(String::new()),
        });
        let far_end = FarEndBus::new();
        let player = Player {
            playback: Playback::new(Arc::clone(&frame), far_end.clone()),
            shared: Arc::clone(&shared),
            updates,
            speaking: false,
        };
        let spawned = thread::Builder::new()
            .name("ene-playback".into())
            .spawn(move || player.run(&incoming));
        if let Err(error) = spawned {
            tracing::warn!(%error, "the audio output thread could not start");
        }
        Self {
            commands: Arc::new(Commands(commands)),
            shared,
            frame,
            far_end,
        }
    }

    /// The far-end reference the microphone's echo canceller learns from.
    pub(crate) fn far_end(&self) -> FarEndBus {
        self.far_end.clone()
    }

    /// Opens the output device ahead of the first reply.
    pub(crate) fn warm(&self) {
        self.send(Command::Warm);
    }

    /// Queues one packet of a reply.
    pub(crate) fn push(&self, packet: &AudioOutput) {
        self.send(Command::Push(Box::new(packet.clone())));
    }

    /// Drops what is queued, e.g. because the user started talking.
    pub(crate) fn interrupt(&self) {
        self.send(Command::Interrupt);
    }

    pub(crate) fn clear(&self) {
        self.send(Command::Clear);
    }

    /// Mirrors the persisted speaker switch onto the output device.
    pub(crate) fn set_speaker(&self, enabled: bool) {
        self.send(Command::SetSpeaker(enabled));
    }

    /// True while a reply is queued or playing.
    pub(crate) fn speaking(&self) -> bool {
        self.shared.speaking.load(Ordering::Relaxed)
    }

    /// The companion whose reply is playing, empty when nothing is.
    pub(crate) fn companion(&self) -> String {
        self.shared
            .companion
            .lock()
            .map_or_else(|_| String::new(), |companion| companion.clone())
    }

    /// The lip driver's meter, shared with the microphone's echo guard.
    pub(crate) fn amplitude(&self) -> Amplitude {
        self.frame.meter()
    }

    fn send(&self, command: Command) {
        if self.commands.0.send(command).is_err() {
            tracing::debug!("the audio output thread has stopped");
        }
    }
}

/// The playback thread: one command at a time, then a settle poll.
struct Player {
    playback: Playback,
    shared: Arc<Ui>,
    updates: updates_channel::Sender<Update>,
    /// The speaking state the UI was last told about.
    speaking: bool,
}

impl Player {
    fn run(mut self, commands: &Receiver<Command>) {
        loop {
            let timeout = if self.speaking {
                ACTIVE_POLL
            } else {
                IDLE_POLL
            };
            match commands.recv_timeout(timeout) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(command) => self.apply(command),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.poll();
        }
    }

    /// Runs one command on the thread that owns the device.
    fn apply(&mut self, command: Command) {
        match command {
            Command::Warm => self.warm(),
            Command::Push(packet) => self.push(&packet),
            Command::Interrupt => self.playback.interrupt(),
            Command::Clear => self.playback.clear(),
            Command::SetSpeaker(enabled) => self.speaker(enabled),
            Command::Shutdown => {}
        }
        self.publish();
    }

    /// Keeps the device open, so the first packet of a reply plays at once.
    fn warm(&mut self) {
        if !self.speaker_enabled() {
            return;
        }
        if let Err(error) = self.playback.ensure_stream() {
            tracing::debug!(%error, "the audio output device is not ready");
        }
    }

    fn push(&mut self, packet: &AudioOutput) {
        if !self.speaker_enabled() {
            return;
        }
        if self.playback.push(packet).is_err() {
            let _sent = self
                .updates
                .try_send(Update::AudioError("音声出力を開けません。".into()));
        }
    }

    fn speaker(&mut self, enabled: bool) {
        self.shared.speaker.store(enabled, Ordering::Relaxed);
        if enabled {
            self.warm();
        } else {
            self.playback.clear();
        }
    }

    fn speaker_enabled(&self) -> bool {
        self.shared.speaker.load(Ordering::Relaxed)
    }

    /// Lets go of an utterance whose audio has fully played.
    fn poll(&mut self) {
        let _settled = self.playback.settle();
        self.publish();
    }

    /// Publishes the speaking state, so the pod redraws once per transition.
    fn publish(&mut self) {
        let speaking = !self.playback.utterance.is_empty();
        self.shared.speaking.store(speaking, Ordering::Relaxed);
        if let Ok(mut companion) = self.shared.companion.lock() {
            companion.clone_from(&self.playback.companion);
        }
        if speaking == self.speaking {
            return;
        }
        self.speaking = speaking;
        let _sent = self.updates.try_send(Update::Speaking);
    }
}

/// The rings the output callback owns: the speaker's queue it drains, and the
/// far-end reference it fills for the echo canceller.
struct OutputRings {
    speaker: Consumer<f32>,
    far: Producer<f32>,
}

/// Starts a stream whose callback only moves samples out of the ring.
fn build(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    rings: OutputRings,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
) -> Result<cpal::Stream> {
    match format {
        SampleFormat::F32 => output::<f32>(device, config, rings, shared, frame),
        SampleFormat::I16 => output::<i16>(device, config, rings, shared, frame),
        SampleFormat::I32 => output::<i32>(device, config, rings, shared, frame),
        SampleFormat::F64 => output::<f64>(device, config, rings, shared, frame),
        SampleFormat::U16 => output::<u16>(device, config, rings, shared, frame),
        _ => anyhow::bail!("the audio output format is unsupported"),
    }
    .map_err(anyhow::Error::from)
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &StreamConfig,
    rings: OutputRings,
    shared: Arc<Shared>,
    frame: Arc<AvatarFrameState>,
) -> Result<cpal::Stream, cpal::Error> {
    let OutputRings {
        speaker: mut consumer,
        far: mut far_producer,
    } = rings;
    let channels = usize::from(config.channels).max(1);
    let failure = Arc::clone(&shared);
    let mut played = 0_u64;
    device.build_output_stream(
        *config,
        move |buffer: &mut [T], _| {
            if shared.flush.swap(false, Ordering::Acquire) {
                let target = shared.target.load(Ordering::Relaxed);
                while played < target {
                    if consumer.pop().is_err() {
                        break;
                    }
                    played += 1;
                }
            }
            let count = buffer.len() / channels;
            let mut energy = 0.0;
            for slot in buffer.chunks_mut(channels) {
                let sample = match consumer.pop() {
                    Ok(sample) => {
                        played += 1;
                        // The echo canceller's reference: never a lock, never an
                        // allocation, and a full ring only drops the reference.
                        let _published = far_producer.push(sample);
                        sample
                    }
                    Err(_) => 0.0,
                };
                energy += sample * sample;
                slot.fill(sample.to_sample::<T>());
            }
            if shared.ended.load(Ordering::Acquire) && consumer.is_empty() {
                shared.ended.store(false, Ordering::Relaxed);
                shared.drained.store(true, Ordering::Release);
                frame.set_playing(false);
            }
            frame.set_amplitude((energy / count.max(1) as f32).sqrt() * LIP_GAIN);
        },
        move |error| {
            tracing::warn!(%error, "the audio output stream failed");
            failure.failed.store(true, Ordering::Relaxed);
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_audio_and_stop_from_an_interrupted_utterance_leave_the_new_speaker_alone() {
        let mut playback = Playback::new(Arc::new(AvatarFrameState::default()), FarEndBus::new());
        playback.begin("ene", "new");
        let mut old = AudioOutput {
            companion_id: "ene".into(),
            utterance_id: "old".into(),
            stop: true,
            ..Default::default()
        };
        playback.push(&old).unwrap();
        old.stop = false;
        playback.push(&old).unwrap();
        assert_eq!(playback.utterance, "new");
    }
    #[test]
    fn clearing_playback_drops_the_companion_and_the_utterance() {
        let frame = Arc::new(AvatarFrameState::default());
        let mut playback = Playback::new(frame.clone(), FarEndBus::new());
        playback.begin("companion-a", "utterance-1");
        frame.set_playing(true);
        frame.set_amplitude(0.4);
        frame.speaking(|speaker, rms| assert_eq!((speaker, rms), ("companion-a", 0.4)));

        playback.clear();

        assert_eq!(playback.companion, "");
        assert_eq!(playback.utterance, "");
        assert!(!frame.playing());
        frame.speaking(|speaker, rms| assert_eq!((speaker, rms), ("", 0.)));
    }

    #[test]
    fn a_fully_played_utterance_is_no_longer_speaking() {
        let mut playback = Playback::new(Arc::new(AvatarFrameState::default()), FarEndBus::new());
        playback.begin("ene", "reply");
        assert!(!playback.settle());
        playback.shared.drained.store(true, Ordering::Release);
        assert!(playback.settle());
        assert_eq!(playback.utterance, "");
        assert!(!playback.settle());
    }

    #[test]
    fn clearing_names_the_samples_queued_so_far() {
        let frame = Arc::new(AvatarFrameState::default());
        let mut playback = Playback::new(frame, FarEndBus::new());
        playback.queued = 4_800;
        playback.clear();
        assert_eq!(playback.shared.target.load(Ordering::Relaxed), 4_800);
        assert!(playback.shared.flush.load(Ordering::Relaxed));
    }

    /// The companion the shared state names, as the UI thread would read it.
    fn companion(shared: &Ui) -> String {
        shared
            .companion
            .lock()
            .map_or_else(|_| String::new(), |companion| companion.clone())
    }

    /// A player whose shared state the test can inspect without a device.
    fn player(speaker: bool) -> (Player, Arc<Ui>, updates_channel::Receiver<Update>) {
        let (updates, incoming) = updates_channel::channel(8);
        let shared = Arc::new(Ui {
            speaking: AtomicBool::new(false),
            speaker: AtomicBool::new(speaker),
            companion: Mutex::new(String::new()),
        });
        let player = Player {
            playback: Playback::new(Arc::new(AvatarFrameState::default()), FarEndBus::new()),
            shared: Arc::clone(&shared),
            updates,
            speaking: false,
        };
        (player, shared, incoming)
    }

    #[test]
    fn a_silenced_player_ignores_the_packets_of_a_reply() {
        let (mut player, shared, mut updates) = player(false);
        player.apply(Command::Push(Box::new(AudioOutput {
            companion_id: "ene".into(),
            utterance_id: "reply".into(),
            pcm: vec![0; 320],
            ..Default::default()
        })));
        assert_eq!(player.playback.utterance, "");
        assert!(!shared.speaking.load(Ordering::Relaxed));
        assert_eq!(player.playback.companion, "");
        assert!(matches!(
            updates.try_recv(),
            Err(updates_channel::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_playing_reply_is_reported_once_and_the_interrupt_settles_it() {
        let (mut player, shared, mut updates) = player(true);
        player.playback.begin("ene", "reply");
        player.publish();
        assert!(shared.speaking.load(Ordering::Relaxed));
        assert_eq!(companion(&shared), "ene");
        assert!(matches!(updates.try_recv(), Ok(Update::Speaking)));
        assert!(matches!(
            updates.try_recv(),
            Err(updates_channel::error::TryRecvError::Empty)
        ));

        player.apply(Command::Interrupt);
        assert!(!shared.speaking.load(Ordering::Relaxed));
        assert_eq!(companion(&shared), "");
        assert!(matches!(updates.try_recv(), Ok(Update::Speaking)));
        assert_eq!(player.playback.utterance, "");
    }

    #[test]
    fn clearing_drops_the_playing_companion_and_reports_it() {
        let (mut player, shared, mut updates) = player(true);
        player.playback.begin("ene", "reply");
        player.publish();
        let _reported = updates.try_recv();
        player.apply(Command::Clear);
        assert!(!shared.speaking.load(Ordering::Relaxed));
        assert_eq!(player.playback.companion, "");
        assert!(matches!(updates.try_recv(), Ok(Update::Speaking)));
    }

    #[test]
    fn the_speaker_switch_mirrors_the_persisted_setting() {
        let (mut player, shared, _updates) = player(true);
        player.apply(Command::SetSpeaker(false));
        assert!(!shared.speaker.load(Ordering::Relaxed));
        assert_eq!(player.playback.utterance, "");
        player.apply(Command::SetSpeaker(true));
        assert!(shared.speaker.load(Ordering::Relaxed));
    }

    #[test]
    fn dropping_the_last_handle_tells_the_thread_to_stop() {
        let (sender, incoming) = mpsc::channel();
        drop(Commands(sender));
        assert!(matches!(incoming.recv(), Ok(Command::Shutdown)));
    }

    #[test]
    fn a_silenced_handle_stays_quiet_and_shuts_down() {
        let (updates, _incoming) = updates_channel::channel(8);
        let handle = PlaybackHandle::spawn(Arc::new(AvatarFrameState::default()), false, updates);
        handle.warm();
        handle.push(&AudioOutput {
            companion_id: "ene".into(),
            utterance_id: "reply".into(),
            pcm: vec![0; 320],
            ..Default::default()
        });
        handle.interrupt();
        handle.clear();
        assert!(!handle.speaking());
        assert_eq!(handle.companion(), "");
    }
}
