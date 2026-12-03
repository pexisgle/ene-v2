//! Streaming synthesis: queued sentences converted and paced to the device.
//!
//! The actor holds the speech floor while this job runs, so a cancelled floor
//! stops the stream without waiting for the engine to answer.

use super::{AudioPacket, Tuning, WIRE_RATE, synthesis};
use crate::{
    actor::Host,
    model::{Model, Models, truncate},
};
use ene_rpc as w;
use ene_rpc::pcm::{StreamingResampler, decode, encode};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

/// One utterance's streaming state: the device it plays on, the utterance it
/// reports, and the tuning its engine reads.
pub(crate) struct Utterance {
    pub(super) host: Host,
    pub(super) db: sqlx::SqlitePool,
    pub(super) device_id: String,
    pub(super) generation: u64,
    pub(super) companion_id: String,
    pub(super) utterance_id: String,
    pub(super) voice: String,
    pub(super) tuning: Tuning,
    pub(super) cancel: CancellationToken,
}

impl Utterance {
    /// Publish samples and stream boundaries only while this utterance owns this device.
    async fn send(&self, output: w::AudioOutput) -> bool {
        let packet = AudioPacket {
            device_id: self.device_id.clone(),
            output: w::AudioOutput {
                utterance_id: self.utterance_id.clone(),
                companion_id: self.companion_id.clone(),
                generation: self.generation,
                ..output
            },
        };
        self.host
            .call(move |actor| {
                Box::pin(async move {
                    let output = &packet.output;
                    let current = actor.speech.floor.as_ref().is_some_and(|(companion, id)| {
                        *companion == output.companion_id && *id == output.utterance_id
                    }) && actor
                        .activations
                        .get(output.companion_id.as_str())
                        .is_some_and(|active| {
                            active.generation == output.generation
                                && active.device_id == packet.device_id
                        });
                    Ok(current && actor.audio.send(packet).is_ok())
                })
            })
            .await
            .unwrap_or(false)
    }
}

/// Synthesizes queued sentences and streams their PCM to the active device.
pub(super) async fn speak_sentences(
    models: Models,
    selection: w::ModelSelection,
    connection: w::Connection,
    utterance: Utterance,
    mut queue: tokio::sync::mpsc::Receiver<String>,
) {
    let completed = stream_sentences(models, selection, connection, &utterance, &mut queue).await;
    if !completed && !utterance.cancel.is_cancelled() {
        utterance
            .send(w::AudioOutput {
                stop: true,
                ..Default::default()
            })
            .await;
    }
    close(&utterance, &utterance.cancel).await;
}

async fn stream_sentences(
    models: Models,
    selection: w::ModelSelection,
    connection: w::Connection,
    utterance: &Utterance,
    queue: &mut tokio::sync::mpsc::Receiver<String>,
) -> bool {
    let cancel = utterance.cancel.clone();
    let mut tuning = utterance.tuning.clone();
    for decision in crate::plugins::hooks(
        &utterance.db,
        ene_plugin::HookEvent::PreSpeech {
            companion_id: utterance.companion_id.clone(),
        },
        &cancel,
    )
    .await
    {
        if let ene_plugin::HookDecision::TuneSpeech { speed } = decision {
            tuning = tuning.with_speed(speed);
        }
    }
    let initialized = tokio::select! {
        () = cancel.cancelled() => return false,
        model = models.model(selection, connection) => model,
    };
    let Ok(model) = initialized else {
        return false;
    };
    let mut spoken = false;
    while let Some(sentence) = next_sentence(queue, &cancel).await {
        if !render_and_play(&model, &sentence, utterance, &tuning)
            .await
            .unwrap_or(false)
        {
            return false;
        }
        spoken = true;
    }
    if !cancel.is_cancelled() && spoken {
        utterance
            .send(w::AudioOutput {
                sample_rate: WIRE_RATE,
                end: true,
                ..Default::default()
            })
            .await;
    }
    true
}

/// Waits for the next sentence; `None` means the queue closed or the utterance
/// was cancelled.
async fn next_sentence(
    queue: &mut tokio::sync::mpsc::Receiver<String>,
    cancel: &CancellationToken,
) -> Option<String> {
    tokio::select! {
        () = cancel.cancelled() => None,
        text = queue.recv() => text,
    }
}

/// Keeps one resampler for a sentence so an HTTP chunk boundary never resets its filter.
async fn render_and_play(
    model: &Model,
    sentence: &str,
    utterance: &Utterance,
    tuning: &Tuning,
) -> anyhow::Result<bool> {
    // The network deadline measures the engine, independent of how long playback
    // takes. Both futures end with this utterance; its byte and event budgets
    // bound everything queued between them.
    let (sender, mut audio) = tokio::sync::mpsc::unbounded_channel();
    let render = render_samples(model, sentence, utterance, tuning, sender);
    let playback = async {
        while let Some(pcm) = audio.recv().await {
            anyhow::ensure!(
                play(utterance, &pcm, WIRE_RATE, &utterance.cancel).await,
                "playback interrupted"
            );
        }
        anyhow::Ok(())
    };
    let (spoken, ()) = tokio::try_join!(render, playback)?;
    Ok(spoken)
}

async fn render_samples(
    model: &Model,
    sentence: &str,
    utterance: &Utterance,
    tuning: &Tuning,
    audio: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
) -> anyhow::Result<bool> {
    let cancel = &utterance.cancel;
    let stream = synthesis::samples(
        model,
        truncate(sentence, 4096),
        utterance.voice.clone(),
        tuning,
        cancel,
    );
    tokio::pin!(stream);
    let mut filter = None;
    let mut received = 0;
    let mut produced = 0;
    loop {
        let part = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(false),
            part = stream.next() => part,
        };
        let Some(part) = part else { break };
        let (pcm, rate) = part?;
        received += pcm.len();
        anyhow::ensure!(
            received <= 12 * 1024 * 1024
                && pcm.len().is_multiple_of(2)
                && (8000..=192_000).contains(&rate),
            "invalid speech audio"
        );
        // Bound CPU and memory even when a buffered provider returns a very long clip.
        for chunk in pcm.chunks(8192) {
            let converted;
            let chunk = if rate == WIRE_RATE {
                chunk
            } else {
                let resampler = match &mut filter {
                    Some(resampler) => resampler,
                    None => filter.insert(StreamingResampler::new(rate, WIRE_RATE)?),
                };
                converted = encode(&resampler.push(&decode(chunk))?);
                &converted
            };
            produced += chunk.len();
            anyhow::ensure!(produced <= 12 * 1024 * 1024, "speech exceeds audio budget");
            if !chunk.is_empty() {
                audio
                    .send(chunk.to_owned())
                    .map_err(|_| anyhow::anyhow!("playback interrupted"))?;
            }
        }
    }
    if let Some(mut filter) = filter {
        let tail = encode(&filter.finish()?);
        anyhow::ensure!(
            produced + tail.len() <= 12 * 1024 * 1024,
            "speech exceeds audio budget"
        );
        if !tail.is_empty() {
            audio
                .send(tail)
                .map_err(|_| anyhow::anyhow!("playback interrupted"))?;
        }
    }
    Ok(received > 0)
}

/// Streams one sentence at its own pace; `false` means the listener left.
async fn play(utterance: &Utterance, pcm: &[u8], rate: u32, cancel: &CancellationToken) -> bool {
    for chunk in pcm.chunks(8192) {
        if cancel.is_cancelled() {
            return false;
        }
        if !utterance
            .send(w::AudioOutput {
                pcm: chunk.to_vec(),
                sample_rate: rate,
                ..Default::default()
            })
            .await
        {
            return false;
        }
        let duration =
            std::time::Duration::from_secs_f64(chunk.len() as f64 / f64::from(rate) / 2.0);
        tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            () = tokio::time::sleep(duration.mul_f64(0.8)) => {}
        }
    }
    true
}

/// Releases the floor and lets the plugins observe the finished utterance.
async fn close(utterance: &Utterance, cancel: &CancellationToken) {
    let (spoken, finished) = (
        utterance.companion_id.clone(),
        utterance.utterance_id.clone(),
    );
    let _completed = utterance
        .host
        .call(move |actor| {
            Box::pin(async move {
                crate::voice::finish_speech(actor, &spoken, &finished);
                Ok(())
            })
        })
        .await;
    let _observed = crate::plugins::hooks(
        &utterance.db,
        ene_plugin::HookEvent::PostSpeech {
            companion_id: utterance.companion_id.clone(),
        },
        cancel,
    )
    .await;
}
