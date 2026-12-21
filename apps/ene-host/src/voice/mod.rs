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
use anyhow::Result;
use ene_rpc::{self as w, model_selection::Role};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub(crate) struct AudioPacket {
    pub device_id: String,
    pub output: w::AudioOutput,
}

/// How one utterance sounds: the shared speed, and the model's own settings,
/// which only that model's engine reads.
#[derive(Clone, Debug)]
pub(crate) struct Tuning {
    pub(crate) speed: f32,
    pub(crate) params: serde_json::Map<String, serde_json::Value>,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            speed: 1.0,
            params: serde_json::Map::new(),
        }
    }
}

impl Tuning {
    /// Reads a stored voice, clamping the speed an engine cannot honour.
    pub(crate) fn from_voice(voice: Option<&w::Voice>) -> Self {
        let Some(voice) = voice else {
            return Self::default();
        };
        Self::default()
            .with_speed(voice.speed.unwrap_or(1.0).clamp(0.5, 2.0))
            .with_params(&voice.params_json)
    }

    fn with_params(mut self, json: &str) -> Self {
        if let Ok(serde_json::Value::Object(params)) = serde_json::from_str(json) {
            self.params = params;
        }
        self
    }

    /// A number the engine reads from `params`, kept inside its range.
    pub(crate) fn number(&self, key: &str, range: std::ops::RangeInclusive<f32>) -> Option<f32> {
        #[allow(clippy::cast_possible_truncation)]
        let value = self.params.get(key)?.as_f64()? as f32;
        value
            .is_finite()
            .then(|| value.clamp(*range.start(), *range.end()))
    }

    /// A late-binding plugin may retune the speed while the floor is held.
    pub(crate) fn with_speed(mut self, speed: f32) -> Self {
        if speed.is_finite() && (0.5..=2.0).contains(&speed) {
            self.speed = speed;
        }
        self
    }
}

/// The speaker and tuning a companion has for `model`. A model it has no
/// voice for speaks in the engine's default speaker.
fn speech_settings(companion: &w::Companion, model: &str) -> (String, Tuning) {
    let voice = companion.voices.iter().find(|voice| voice.model == model);
    (
        voice.map_or_else(String::new, |voice| voice.voice.clone()),
        Tuning::from_voice(voice),
    )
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
}

/// Loads what the first sentence would otherwise wait for: a VOICEVOX style.
/// A style that will not load costs one round-trip later, never the turn.
async fn warm(models: &Models, model: &Model, voice: &str) {
    if let crate::model::Adapter::Voicevox = model.adapter
        && let Err(error) = models.voicevox.warm_speaker(model, voice).await
    {
        tracing::debug!(%error, "the speech engine did not load its style");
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

impl SpeechSetup {
    /// How this voice's speech model wants a reply written.
    pub(crate) fn guide(&self) -> ene_core::speech_guide::SpeechGuide {
        ene_core::speech_guide::SpeechGuide::from_params(&self.tuning.params)
    }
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
    let (voice, tuning) = speech_settings(&companion, &selection.model);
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
    let (speed, ()) = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("speech cancelled")),
        resolved = futures_util::future::join(hook, warm(models, &model, &voice)) => resolved,
    };
    let tuning = match speed {
        Some(speed) => tuning.with_speed(speed),
        None => tuning,
    };
    Ok(PreparedSpeech {
        model,
        tuning,
        voice,
    })
}

/// The models the companions on one device will use, resolved ahead so the
/// first turn finds them ready: resolving starts a host-run engine, and a
/// voice is loaded where its engine needs it.
type Warmup = Vec<(w::ModelSelection, w::Connection, String)>;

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
) -> Result<ResolvedStt> {
    let (models, binding, companions, warmup) = host
        .call({
            let device = device.clone();
            move |actor| {
                Box::pin(async move {
                    crate::device::active(actor, &device, generation)?;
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
                        .find(|companion| {
                            companion
                                .models
                                .iter()
                                .any(|model| model.role == Role::Transcription)
                        })
                        .ok_or_else(|| invalid("no transcription model configured"))?;
                    let selection = actor.selection(selected, Role::Transcription).await?;
                    let warmup = collect_warmup(actor, &companions).await;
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

/// Collects the dialogue and speech models the companions on this device use.
async fn collect_warmup(actor: &mut Actor, companions: &[w::Companion]) -> Warmup {
    let mut warmup = Warmup::new();
    for companion in companions {
        if let Ok((selection, connection)) = actor.selection(companion, Role::Dialogue).await {
            warmup.push((selection, connection, String::new()));
        }
        if let Ok(Some(setup)) = speech_setup(actor, &companion.id).await {
            warmup.push((setup.selection, setup.connection, setup.voice));
        }
    }
    warmup
}

/// Warms `warmup` in the background: a failure costs one round-trip later,
/// never this turn.
fn start_warmup(models: &Models, warmup: Warmup) {
    for (selection, connection, voice) in warmup {
        let models = models.clone();
        drop(tokio::spawn(async move {
            match models.model(selection, connection).await {
                Ok(model) => warm(&models, &model, &voice).await,
                Err(error) => tracing::debug!(%error, "a model was not warmed"),
            }
        }));
    }
}

/// The companion holding the floor on `device`, if one is speaking there.
pub(crate) fn speaking_on(actor: &Actor, device: &str) -> Option<String> {
    let (companion, _) = actor.speech.floor.as_ref()?;
    let active = actor.activations.get(companion.as_str())?;
    (active.device_id == device).then(|| companion.clone())
}

/// Whether a companion on `device` is speaking or still preparing its reply.
pub(crate) fn busy_on(actor: &Actor, device: &str) -> bool {
    speaking_on(actor, device).is_some()
        || actor.conversations.turns.iter().any(|(companion, turn)| {
            !turn.cancel.is_cancelled()
                && actor
                    .activations
                    .get(companion.as_str())
                    .is_some_and(|active| active.device_id == device)
        })
}

/// One open input stream on a device. While any is open, a voice that has not
/// started there waits, so a reply never starts talking over the speaker;
/// one already playing keeps playing until the speaker is judged to interrupt.
pub(crate) struct Listening {
    host: Host,
    device: String,
}

impl Listening {
    pub(crate) async fn start(host: &Host, device: String) -> Result<Self> {
        let listening = device.clone();
        host.call(move |actor| {
            Box::pin(async move {
                *actor.speech.listening.entry(listening).or_default() += 1;
                actor.sync_audio_route();
                Ok(())
            })
        })
        .await?;
        Ok(Self {
            host: host.clone(),
            device,
        })
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        let device = std::mem::take(&mut self.device);
        let host = self.host.clone();
        tokio::spawn(async move {
            let _stopped = host
                .call(move |actor| {
                    Box::pin(async move {
                        if let Some(open) = actor.speech.listening.get_mut(&device) {
                            *open -= 1;
                            if *open == 0 {
                                actor.speech.listening.remove(&device);
                            }
                        }
                        actor.sync_audio_route();
                        Ok::<(), anyhow::Error>(())
                    })
                })
                .await;
        });
    }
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
    let (voice, tuning, model) = match prepared {
        Some(prepared) => (prepared.voice, prepared.tuning, Some(prepared.model)),
        None => {
            let (voice, tuning) = speech_settings(&companion, &selection.model);
            (voice, tuning, None)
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

/// Transcribes one finished utterance and hands it to the companions.
#[cfg(test)]
pub(crate) async fn transcribe_capture(
    host: &Host,
    device: &str,
    generation: u64,
    pcm: Vec<u8>,
) -> Result<w::Transcription> {
    let resolved = resolve_stt(host, device.to_owned(), generation).await?;
    let cancel = host.shutdown.child_token();
    let _cancel = cancel.clone().drop_guard();
    let text = transcribe(&resolved.model, 16_000, pcm, &cancel).await?;
    submit_voice_transcript(host, (device.to_owned(), generation), text, None, None).await
}

/// Hands a committed transcript to the companions listening on `device`.
///
/// The turn starts on the actor once, which is what keeps the final transcript
/// off the transcription path: the client's answer arrives before the dialogue
/// begins.
pub(crate) async fn submit_voice_transcript(
    host: &Host,
    (device, generation): (String, u64),
    text: String,
    trace: Option<Arc<parking_lot::Mutex<latency::TurnTrace>>>,
    draft: Option<crate::chat::Draft>,
) -> Result<w::Transcription> {
    // A transcript with nothing actionable - bare punctuation or a noise tag
    // like "[雑音]" - answers the client without ever starting a turn.
    if !ene_core::utterance::is_actionable_transcript(&text) {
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
                    .send_group_with_trace(companions, text, trace, draft)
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
