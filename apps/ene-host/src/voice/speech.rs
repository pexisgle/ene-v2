//! Streaming synthesis: queued sentences converted and paced to the device.
//!
//! The actor holds the speech floor while this job runs, so a cancelled floor
//! stops the stream without waiting for the engine to answer.

use super::{AudioPacket, Tuning, WIRE_RATE, resample_pcm16_mono, synthesize};
use crate::{
    actor::Host,
    model::{Model, Models, truncate},
};
use ene_rpc as w;
use tokio_util::sync::CancellationToken;

/// One utterance's streaming state: the device it plays on, the utterance it
/// reports, and the tuning its engine reads.
pub(crate) struct Utterance {
    pub(super) host: Host,
    pub(super) db: sqlx::SqlitePool,
    pub(super) audio: tokio::sync::broadcast::Sender<AudioPacket>,
    pub(super) device_id: String,
    pub(super) generation: u64,
    pub(super) companion_id: String,
    pub(super) utterance_id: String,
    pub(super) voice: String,
    pub(super) tuning: Tuning,
    pub(super) cancel: CancellationToken,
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
        let _closed = utterance.audio.send(AudioPacket {
            device_id: utterance.device_id.clone(),
            output: w::AudioOutput {
                utterance_id: utterance.utterance_id.clone(),
                companion_id: utterance.companion_id.clone(),
                generation: utterance.generation,
                stop: true,
                ..Default::default()
            },
        });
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
        let Some((pcm, rate)) = render(&model, &sentence, &utterance.voice, &tuning, &cancel).await
        else {
            return false;
        };
        spoken = true;
        if !play(utterance, &pcm, rate, &cancel).await {
            return false;
        }
    }
    if !cancel.is_cancelled() && spoken {
        let _closed = utterance.audio.send(AudioPacket {
            device_id: utterance.device_id.clone(),
            output: w::AudioOutput {
                utterance_id: utterance.utterance_id.clone(),
                companion_id: utterance.companion_id.clone(),
                generation: utterance.generation,
                sample_rate: WIRE_RATE,
                end: true,
                ..Default::default()
            },
        });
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

/// Synthesizes one sentence and normalizes it to the wire rate, so the client
/// receives one format whatever the engine answered.
async fn render(
    model: &Model,
    sentence: &str,
    voice: &str,
    tuning: &Tuning,
    cancel: &CancellationToken,
) -> Option<(Vec<u8>, u32)> {
    let (pcm, rate) = tokio::select! {
        () = cancel.cancelled() => return None,
        result = synthesize(model, truncate(sentence, 4096), voice.to_owned(), tuning, cancel) => result.ok()?,
    };
    if pcm.len() > 12 * 1024 * 1024 || !pcm.len().is_multiple_of(2) || rate == 0 {
        return None;
    }
    let pcm = if rate == WIRE_RATE {
        pcm
    } else {
        // Resampling one sentence is pure CPU work; it runs off the runtime so
        // the queued sentences and the transcription stream keep flowing.
        tokio::task::spawn_blocking(move || resample_pcm16_mono(&pcm, rate, WIRE_RATE))
            .await
            .ok()?
            .ok()?
    };
    if pcm.len() > 12 * 1024 * 1024 || !pcm.len().is_multiple_of(2) {
        return None;
    }
    Some((pcm, WIRE_RATE))
}

/// Streams one sentence at its own pace; `false` means the listener left.
async fn play(utterance: &Utterance, pcm: &[u8], rate: u32, cancel: &CancellationToken) -> bool {
    for chunk in pcm.chunks(8192) {
        if cancel.is_cancelled() {
            return false;
        }
        let packet = AudioPacket {
            device_id: utterance.device_id.clone(),
            output: w::AudioOutput {
                utterance_id: utterance.utterance_id.clone(),
                companion_id: utterance.companion_id.clone(),
                generation: utterance.generation,
                pcm: chunk.to_vec(),
                sample_rate: rate,
                ..Default::default()
            },
        };
        if utterance.audio.send(packet).is_err() {
            return false;
        }
        let duration =
            std::time::Duration::from_secs_f64(chunk.len() as f64 / f64::from(rate) / 2.0);
        tokio::time::sleep(duration.mul_f64(0.8)).await;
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
