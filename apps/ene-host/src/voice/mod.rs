//! Speech synthesis and capture for the host's voice pipeline.
//!
//! Synthesis normalizes every engine's answer to 24 kHz mono PCM, applies the
//! character's voice tuning, and streams it to the active device. Capture
//! resamples to 16 kHz before a WAV reaches the transcription engine.

pub(crate) mod latency;
pub(crate) mod options;
mod session;
mod speech;
mod synthesis;
mod transcription;
pub(crate) mod voicevox;
pub(crate) mod wav;

pub(crate) use ene_rpc::pcm::WIRE_RATE;
pub(crate) use synthesis::MAX_AUDIO;

/// The rate transcription engines expect, which the desktop capture path also
/// uses for voice-activity detection.
pub(crate) const TRANSCRIPTION_RATE: u32 = ene_rpc::pcm::VOICE_RATE;
use speech::{Utterance, speak_sentences};
pub(crate) use synthesis::synthesize;
pub(crate) use transcription::transcribe;

use crate::{
    actor::{Actor, Host, id},
    error::invalid,
    model::{Model, Models},
    store,
};
use anyhow::{Result, ensure};
use ene_rpc::{self as w, model_selection::Role};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub(crate) struct AudioPacket {
    pub device_id: String,
    pub output: w::AudioOutput,
}

/// `Character.voice_tuning` clamped to the ranges the engines accept.
#[derive(Clone, Debug)]
pub(crate) struct Tuning {
    pub(crate) speed: f32,
    pub(crate) pitch: f32,
    pub(crate) style: String,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            speed: 1.0,
            pitch: 0.0,
            style: String::new(),
        }
    }
}

impl Tuning {
    /// Reads a character's tuning, clamping what an engine cannot honour.
    pub(crate) fn from_character(tuning: Option<&w::VoiceTuning>) -> Self {
        let Some(tuning) = tuning else {
            return Self::default();
        };
        let speed = if tuning.speed.is_finite() && tuning.speed > 0.0 {
            tuning.speed.clamp(0.5, 2.0)
        } else {
            1.0
        };
        let pitch = if tuning.pitch.is_finite() {
            tuning.pitch.clamp(-0.15, 0.15)
        } else {
            0.0
        };
        Self {
            speed,
            pitch,
            style: tuning.style.trim().to_owned(),
        }
    }

    fn with_override(mut self, value: &w::VoiceOverride) -> Self {
        if let Some(speed) = value.speed {
            self.speed = speed;
        }
        if let Some(pitch) = value.pitch {
            self.pitch = pitch;
        }
        if let Some(style) = &value.style {
            self.style = style.trim().to_owned();
        }
        self
    }

    /// A late-binding plugin may retune the speed while the floor is held.
    pub(crate) fn with_speed(mut self, speed: f32) -> Self {
        if speed.is_finite() && (0.5..=2.0).contains(&speed) {
            self.speed = speed;
        }
        self
    }
}

fn speech_settings(
    character: Option<w::Character>,
    overrides: &w::VoiceOverride,
) -> (String, Tuning) {
    let (default_voice, tuning) = character.map_or_else(
        || (String::new(), Tuning::default()),
        |character| {
            (
                character.voice,
                Tuning::from_character(character.voice_tuning.as_option()),
            )
        },
    );
    let voice = overrides.speaker.clone().unwrap_or(default_voice);
    (voice, tuning.with_override(overrides))
}

/// One utterance's engine, already resolved and warmed.
///
/// Resolving a model is the slowest step before the first sentence, so a turn
/// that already knows its engine hands it over ready to speak. Both stages of a
/// turn speak through the same one, so it is shared rather than taken.
#[derive(Clone)]
pub(crate) struct PreparedSpeech {
    pub(crate) model: Model,
    pub(crate) tuning: Tuning,
    pub(crate) voice: String,
    pub(crate) adapter: &'static str,
}

/// The name a trace reports the engine by.
pub(crate) fn adapter_of(model: &Model) -> &'static str {
    if model.plugin().is_some() {
        "plugin"
    } else if model.is_voicevox() {
        "voicevox"
    } else if model.gemini().is_some() {
        "gemini"
    } else {
        "openai"
    }
}

/// What a companion's reply needs to speak, resolved before its engine is.
///
/// A turn resolves it on the actor, before it is spawned, and hands it to the
/// background warm-up of its engine.
#[derive(Clone)]
pub(crate) struct SpeechSetup {
    pub(crate) companion: String,
    pub(crate) selection: w::ModelSelection,
    pub(crate) connection: w::Connection,
    pub(crate) voice: String,
    pub(crate) tuning: Tuning,
}

/// Resolves the synthesis role and the voice one companion speaks with.
///
/// A companion without a synthesis model has nothing to set up, which is how a
/// turn knows it will not speak.
pub(crate) async fn speech_setup(
    actor: &mut Actor,
    companion_id: &str,
) -> Result<Option<SpeechSetup>> {
    let companion = actor.companion(companion_id).await?;
    let Ok((selection, connection)) = actor.selection(&companion, Role::Synthesis).await else {
        return Ok(None);
    };
    let character = {
        let mut db = actor.db.acquire().await?;
        store::get::<w::Character>(&mut db, "character", &companion.character_id).await?
    };
    let (voice, tuning) = speech_settings(character, &companion.voice_override);
    Ok(Some(SpeechSetup {
        companion: companion_id.to_owned(),
        selection,
        connection,
        voice,
        tuning,
    }))
}

/// Resolves the engine a companion speaks with, and warms the style it needs.
///
/// The `before_speech` hook and the style load both run while the engine is
/// already known, so neither waits for the other.
pub(crate) async fn prepare_speech(
    models: &Models,
    db: &sqlx::SqlitePool,
    setup: SpeechSetup,
    cancel: &CancellationToken,
) -> Result<PreparedSpeech> {
    let SpeechSetup {
        companion,
        selection,
        connection,
        voice,
        tuning,
    } = setup;
    let model = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("speech cancelled")),
        model = models.model(selection, connection) => model?,
    };
    let hook = crate::plugins::before_speech(db, &models.state, &companion);
    let warm = async {
        if !model.is_voicevox() {
            return;
        }
        if let Err(error) = models.voicevox.warm_speaker(&model, &voice).await {
            // A style that would not load costs one round-trip, not the turn.
            tracing::debug!(%error, "the speech engine did not load its style");
        }
    };
    let (speed, ()) = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("speech cancelled")),
        resolved = futures_util::future::join(hook, warm) => resolved,
    };
    let tuning = match speed {
        Some(speed) => tuning.with_speed(speed),
        None => tuning,
    };
    Ok(PreparedSpeech {
        adapter: adapter_of(&model),
        model,
        tuning,
        voice,
    })
}

/// The engines the companions on one device will need before they speak.
#[derive(Default)]
struct Warmup {
    /// Local dialogue models to load in the background.
    local: Vec<String>,
    /// Speech engines whose style is loaded before the first sentence.
    speech: Vec<SpeechSetup>,
}

/// The transcription engine one input stream uses, resolved once per stream.
///
/// Resolving a model reads the actor, the database and the provider, so an
/// interim pass must not do it: every pass of one stream shares this answer.
pub(crate) struct ResolvedStt {
    pub(crate) model: Model,
    pub(crate) companions: Vec<w::Companion>,
}

/// Resolves the transcription model for `device` and starts the engines the
/// companions listening there will need, without waiting for them.
pub(crate) async fn resolve_stt(
    host: &Host,
    device: String,
    generation: u64,
    diagnostic: bool,
) -> Result<ResolvedStt> {
    let (models, binding, companions, warmup) = host
        .call({
            let device = device.clone();
            move |actor| {
                Box::pin(async move {
                    let binding_id = crate::device::active(actor, &device, generation)?
                        .companion_id
                        .clone();
                    let mut db = actor.db.acquire().await?;
                    let mut companions: Vec<w::Companion> =
                        store::list(&mut db, "companion").await?;
                    drop(db);
                    companions.retain(|companion| {
                        actor
                            .activations
                            .get(companion.id.as_str())
                            .is_some_and(|active| active.device_id == device)
                    });
                    let selected = companions
                        .iter()
                        .filter(|companion| !diagnostic || companion.id == binding_id)
                        .find(|companion| {
                            companion
                                .models
                                .iter()
                                .any(|model| model.role == Role::Transcription)
                        })
                        .ok_or_else(|| invalid("no transcription model configured"))?;
                    let selection = actor.selection(selected, Role::Transcription).await?;
                    let warmup = collect_warmup(actor, &companions, diagnostic).await;
                    Ok((actor.models.clone(), selection, companions, warmup))
                })
            }
        })
        .await?;
    let (selection, connection) = binding;
    let model = models.model(selection, connection).await?;
    start_warmup(&models, warmup);
    Ok(ResolvedStt { model, companions })
}

/// Collects the engines a turn on this device will wait for if nobody warms
/// them first: a local dialogue model and a VOICEVOX style.
async fn collect_warmup(
    actor: &mut Actor,
    companions: &[w::Companion],
    diagnostic: bool,
) -> Warmup {
    let mut warmup = Warmup::default();
    // A diagnostic pass answers the client alone, so nothing will speak.
    if diagnostic {
        return warmup;
    }
    for companion in companions {
        if let Ok((selection, connection)) = actor.selection(companion, Role::Dialogue).await
            && connection.adapter == crate::local::ADAPTER
        {
            warmup.local.push(selection.model);
        }
        match speech_setup(actor, &companion.id).await {
            Ok(Some(setup)) if setup.connection.adapter == "voicevox" => {
                warmup.speech.push(setup);
            }
            Ok(_) | Err(_) => {}
        }
    }
    warmup
}

/// Starts the warm-up of `warmup` in the background: a failure costs one
/// round-trip later, never this turn.
fn start_warmup(models: &Models, warmup: Warmup) {
    for model in warmup.local {
        models.local.warm(model);
    }
    if warmup.speech.is_empty() {
        return;
    }
    let (models, db) = (models.clone(), models.db.clone());
    drop(tokio::spawn(async move {
        let cancel = CancellationToken::new();
        for setup in warmup.speech {
            if let Err(error) = prepare_speech(&models, &db, setup, &cancel).await {
                tracing::debug!(%error, "the speech engine was not warmed");
            }
        }
    }));
}

pub(crate) fn stop_speech(actor: &mut Actor, companion: &str) {
    if let Some(previous) = actor.speech.speaking.remove(companion) {
        previous.cancel();
    }
    let utterance_id = actor
        .speech
        .floor
        .take_if(|(floor, _)| floor == companion)
        .map_or_default(|(_, utterance)| utterance);
    if let Some(active) = actor.activations.get(companion) {
        let _no_receivers = actor.audio.send(AudioPacket {
            device_id: active.device_id.clone(),
            output: w::AudioOutput {
                generation: active.generation,
                companion_id: companion.into(),
                utterance_id,
                stop: true,
                ..Default::default()
            },
        });
    }
    actor.sync_audio_route();
}

/// Releases the floor when this utterance still holds it. Clients leave their
/// speaking state when their own audio drains.
pub(crate) fn finish_speech(actor: &mut Actor, companion: &str, utterance_id: &str) {
    if actor
        .speech
        .floor
        .as_ref()
        .is_none_or(|(floor, utterance)| floor != companion || utterance != utterance_id)
    {
        return;
    }
    actor.speech.floor = None;
    actor.speech.speaking.remove(companion);
    actor.sync_audio_route();
}

pub(crate) async fn speech_queue(
    actor: &mut Actor,
    companion_id: &str,
) -> Result<Option<tokio::sync::mpsc::Sender<String>>> {
    speech_queue_with(actor, companion_id, None, None).await
}

/// Starts one utterance and its queue of sentences.
///
/// `prepared` hands over an engine that is already resolved and warmed, and
/// `trace` follows the turn from the first audio the listener hears.
pub(crate) async fn speech_queue_with(
    actor: &mut Actor,
    companion_id: &str,
    prepared: Option<PreparedSpeech>,
    trace: Option<Arc<parking_lot::Mutex<latency::TurnTrace>>>,
) -> Result<Option<tokio::sync::mpsc::Sender<String>>> {
    let Some(active) = actor.activations.get(companion_id) else {
        return Ok(None);
    };
    if actor.audio.receiver_count() == 0 || !actor.devices.contains_key(active.device_id.as_str()) {
        return Ok(None);
    }
    let generation = active.generation;
    let device_id = active.device_id.clone();
    let companion = actor.companion(companion_id).await?;
    let Ok((selection, connection)) = actor.selection(&companion, Role::Synthesis).await else {
        return Ok(None);
    };
    let (voice, tuning, model, adapter) = match prepared {
        Some(prepared) => (
            prepared.voice,
            prepared.tuning,
            Some(prepared.model),
            Some(prepared.adapter),
        ),
        None => {
            let character = {
                let mut db = actor.db.acquire().await?;
                store::get::<w::Character>(&mut db, "character", &companion.character_id).await?
            };
            let (voice, tuning) = speech_settings(character, &companion.voice_override);
            (voice, tuning, None, None)
        }
    };
    // A companion only speaks while it holds the global floor, so taking it
    // from the previous speaker also stops that companion's playback.
    if let Some((other, _)) = actor.speech.floor.clone()
        && other != companion_id
    {
        stop_speech(actor, &other);
    }
    stop_speech(actor, companion_id);
    let cancel = actor.host.shutdown.child_token();
    actor
        .speech
        .speaking
        .insert(companion_id.into(), cancel.clone());
    let utterance_id = id();
    actor.speech.floor = Some((companion_id.to_owned(), utterance_id.clone()));
    // The utterance starts sending as soon as it is spawned, so the route it
    // reads has to be published before it exists.
    actor.sync_audio_route();
    let (out, queue) = tokio::sync::mpsc::channel::<String>(8);
    let utterance = Utterance {
        host: actor.host.clone(),
        db: actor.db.clone(),
        device_id,
        generation,
        companion_id: companion_id.to_owned(),
        utterance_id,
        voice,
        tuning,
        model,
        adapter,
        cache_hit: Arc::default(),
        trace,
        cancel,
    };
    actor.jobs.spawn(speak_sentences(
        actor.models.clone(),
        selection,
        connection,
        utterance,
        queue,
    ));
    Ok(Some(out))
}

pub(crate) async fn speak_if_configured(
    actor: &mut Actor,
    companion: &str,
    text: String,
) -> Result<()> {
    if let Some(queue) = speech_queue(actor, companion).await? {
        let _closed = queue.try_send(text);
    }
    Ok(())
}

pub(crate) async fn speak(actor: &mut Actor, request: w::SpeakRequest) -> Result<w::Empty> {
    if request.text.trim().is_empty() || request.text.len() > 4096 {
        return Err(invalid("invalid speech text"));
    }
    let speech = speech_queue(actor, &request.companion_id)
        .await?
        .ok_or_else(|| invalid("speech requires an active device and a synthesis model"))?;
    speech.try_send(request.text)?;
    let reply = w::Empty::default();
    Ok(reply)
}

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "a verification test feeds the host a capture")
)]
pub(crate) struct AudioCapture {
    pub device: String,
    pub generation: u64,
    pub rate: u32,
    pub pcm: Vec<u8>,
    pub diagnostic: bool,
    /// Interim passes answer text without taking the turn; the commit is final.
    /// An interim pass does no final-only work, and the resampling and encoding
    /// it shares with the commit both run off the async runtime, so a pass while
    /// the speaker is still talking never holds a worker.
    pub finalize: bool,
}

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "a verification test feeds the host a capture")
)]
pub(crate) async fn transcribe_capture(
    host: &Host,
    capture: AudioCapture,
) -> Result<w::Transcription> {
    let AudioCapture {
        device,
        generation,
        rate,
        pcm,
        diagnostic,
        finalize,
    } = capture;
    ensure!(
        (8000..=192_000).contains(&rate)
            && !pcm.is_empty()
            && pcm.len().is_multiple_of(2)
            && pcm.len() <= 4 * 1024 * 1024,
        "invalid PCM input"
    );
    let resolved = resolve_stt(host, device.clone(), generation, diagnostic).await?;
    let cancel = host.shutdown.child_token();
    let _cancel = cancel.clone().drop_guard();
    let text = transcribe(&resolved.model, rate, pcm, &cancel).await?;
    if !finalize {
        return Ok(w::Transcription {
            text,
            is_final: false,
            ..Default::default()
        });
    }
    submit_voice_transcript(
        host,
        TranscriptionTarget {
            device,
            generation,
            diagnostic,
        },
        text,
        None,
        None,
    )
    .await
}

/// The device one transcript belongs to.
pub(crate) struct TranscriptionTarget {
    pub(crate) device: String,
    pub(crate) generation: u64,
    pub(crate) diagnostic: bool,
}

/// Hands a committed transcript to the companions listening on `device`.
///
/// The turn starts on the actor once, which is what keeps the final transcript
/// off the transcription path: the client's answer arrives before the dialogue
/// begins.
pub(crate) async fn submit_voice_transcript(
    host: &Host,
    target: TranscriptionTarget,
    text: String,
    trace: Option<Arc<parking_lot::Mutex<latency::TurnTrace>>>,
    speculative: Option<crate::chat::SpeculativeTurn>,
) -> Result<w::Transcription> {
    let TranscriptionTarget {
        device,
        generation,
        diagnostic,
    } = target;
    // A transcript with nothing actionable - bare punctuation or a noise tag
    // like "[雑音]" - answers the client without ever starting a turn.
    if !ene_core::turn_detect::is_actionable_transcript(&text) || diagnostic {
        host.call(move |actor| {
            Box::pin(async move {
                crate::device::active(actor, &device, generation)?;
                Ok(())
            })
        })
        .await?;
        return Ok(w::Transcription {
            text,
            is_final: true,
            ..Default::default()
        });
    }
    let transcript = text.clone();
    let receipt = host
        .call(move |actor| {
            Box::pin(async move {
                crate::device::active(actor, &device, generation)?;
                let mut db = actor.db.acquire().await?;
                let mut companions: Vec<w::Companion> = store::list(&mut db, "companion").await?;
                drop(db);
                companions.retain(|companion| {
                    actor
                        .activations
                        .get(companion.id.as_str())
                        .is_some_and(|active| active.device_id == device)
                });
                actor
                    .send_group_with_trace(companions, text, trace, speculative)
                    .await
            })
        })
        .await?;
    Ok(w::Transcription {
        text: transcript,
        id: receipt.id,
        is_final: true,
        ..Default::default()
    })
}

#[cfg(test)]
mod companion_voice_tests {
    use super::*;

    #[test]
    fn a_companion_overrides_individual_voice_values_without_changing_the_character() {
        let character = w::Character {
            voice: "character voice".into(),
            voice_tuning: Some(w::VoiceTuning {
                speed: 1.25,
                pitch: 0.1,
                style: "character style".into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        let (voice, tuning) = speech_settings(
            Some(character.clone()),
            &w::VoiceOverride {
                speaker: Some("companion voice".into()),
                pitch: Some(0.0),
                ..Default::default()
            },
        );
        assert_eq!(voice, "companion voice");
        assert_eq!(tuning.speed, 1.25);
        assert_eq!(tuning.pitch, 0.0);
        assert_eq!(tuning.style, "character style");
        let (voice, tuning) = speech_settings(Some(character), &w::VoiceOverride::default());
        assert_eq!(voice, "character voice");
        assert_eq!(tuning.pitch, 0.1);
    }
}
