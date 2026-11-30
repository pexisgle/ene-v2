//! Speech synthesis and capture for the host's voice pipeline.
//!
//! Synthesis normalizes every engine's answer to 24 kHz mono PCM, applies the
//! character's voice tuning, and streams it to the active device. Capture
//! resamples to 16 kHz before a WAV reaches the transcription engine.

pub(crate) mod options;
mod pcm;
mod speech;
mod synthesis;
mod transcription;

pub(crate) use ene_rpc::pcm::WIRE_RATE;
pub(crate) use pcm::{TRANSCRIPTION_RATE, resample_pcm16_mono};
use speech::{Utterance, speak_sentences};
pub(crate) use synthesis::synthesize;
pub(crate) use transcription::transcribe;

use crate::device::DeviceCommands as _;
use crate::{
    actor::{Actor, Host, id},
    error::invalid,
    store,
};
use anyhow::{Result, ensure};
use ene_rpc::{self as w, event::Payload, model_selection::Role};

#[derive(Clone, Debug)]
pub(crate) struct AudioPacket {
    pub device_id: String,
    pub output: w::AudioOutput,
}

/// `Character.voice_tuning` clamped to the ranges the engines accept.
#[derive(Clone, Debug)]
pub(crate) struct Tuning {
    speed: f32,
    pitch: f32,
    style: String,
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

    pub(crate) fn speed(&self) -> f32 {
        self.speed
    }

    pub(crate) fn pitch(&self) -> f32 {
        self.pitch
    }

    pub(crate) fn style(&self) -> &str {
        &self.style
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

    /// VOICEVOX reads tonal emphasis from a style that is a number; prose
    /// styles are instructions for the TTS engines that accept them.
    pub(crate) fn intonation(&self) -> Option<f32> {
        self.style
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite())
            .map(|value| value.clamp(0.0, 2.0))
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

pub(crate) trait VoiceCommands {
    fn stop_speech(&mut self, companion: &str);
    fn finish_speech(&mut self, companion: &str, utterance_id: &str);
    async fn speech_queue(
        &mut self,
        companion_id: &str,
    ) -> Result<Option<tokio::sync::mpsc::Sender<String>>>;
    async fn speak_if_configured(&mut self, companion: &str, text: String) -> Result<()>;
    async fn speak(&mut self, request: w::SpeakRequest) -> Result<w::Empty>;
}

impl VoiceCommands for Actor {
    fn stop_speech(&mut self, companion: &str) {
        if let Some(previous) = self.speech.remove(companion) {
            previous.cancel();
        }
        if self
            .speech_floor
            .as_ref()
            .is_some_and(|(floor, _)| floor == companion)
        {
            self.speech_floor = None;
        }
        if let Some(active) = self.activations.get(companion) {
            let _no_receivers = self.audio.send(AudioPacket {
                device_id: active.device_id.clone(),
                output: w::AudioOutput {
                    generation: active.generation,
                    companion_id: companion.into(),
                    stop: true,
                    ..Default::default()
                },
            });
        }
    }

    /// Releases the floor when this utterance still holds it and reports the
    /// utterance as finished so clients can leave their speaking state.
    fn finish_speech(&mut self, companion: &str, utterance_id: &str) {
        if self
            .speech_floor
            .as_ref()
            .is_none_or(|(floor, utterance)| floor != companion || utterance != utterance_id)
        {
            return;
        }
        self.speech_floor = None;
        self.speech.remove(companion);
        self.emit(Payload::SpeechCompleted(Box::new(w::SpeechCompleted {
            companion_id: companion.into(),
            utterance_id: utterance_id.into(),
            ..Default::default()
        })));
    }

    async fn speech_queue(
        &mut self,
        companion_id: &str,
    ) -> Result<Option<tokio::sync::mpsc::Sender<String>>> {
        let Some(active) = self.activations.get(companion_id) else {
            return Ok(None);
        };
        if self.audio.receiver_count() == 0 || !self.devices.contains_key(active.device_id.as_str())
        {
            return Ok(None);
        }
        let generation = active.generation;
        let device_id = active.device_id.clone();
        let companion = self.companion(companion_id).await?;
        let Ok((selection, connection)) = self.selection(&companion, Role::Synthesis).await else {
            return Ok(None);
        };
        let character = {
            let mut db = self.db.acquire().await?;
            store::get::<w::Character>(&mut db, "character", &companion.character_id).await?
        };
        let (voice, tuning) = speech_settings(character, &companion.voice_override);
        // A companion only speaks while it holds the global floor, so taking it
        // from the previous speaker also stops that companion's playback.
        if let Some((other, _)) = self.speech_floor.clone()
            && other != companion_id
        {
            self.stop_speech(&other);
        }
        self.stop_speech(companion_id);
        let cancel = self.host.shutdown.child_token();
        self.speech.insert(companion_id.into(), cancel.clone());
        let utterance_id = id();
        self.speech_floor = Some((companion_id.to_owned(), utterance_id.clone()));
        let (out, queue) = tokio::sync::mpsc::channel::<String>(8);
        let utterance = Utterance {
            host: self.host.clone(),
            db: self.db.clone(),
            audio: self.audio.clone(),
            device_id,
            generation,
            companion_id: companion_id.to_owned(),
            utterance_id,
            voice,
            tuning,
            cancel,
        };
        self.jobs.spawn(speak_sentences(
            self.models.clone(),
            selection,
            connection,
            utterance,
            queue,
        ));
        Ok(Some(out))
    }

    async fn speak_if_configured(&mut self, companion: &str, text: String) -> Result<()> {
        if let Some(queue) = self.speech_queue(companion).await? {
            let _closed = queue.try_send(text);
        }
        Ok(())
    }

    async fn speak(&mut self, request: w::SpeakRequest) -> Result<w::Empty> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("speak", &request))?;
        let mut db = self.db.acquire().await?;
        if let Some(saved) = store::replay(&mut db, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        if request.text.trim().is_empty() || request.text.len() > 4096 {
            return Err(invalid("invalid speech text"));
        }
        let speech = self
            .speech_queue(&request.companion_id)
            .await?
            .ok_or_else(|| invalid("speech requires an active device and a synthesis model"))?;
        speech.try_send(request.text)?;
        let reply = w::Empty::default();
        store::acknowledge(&mut db, &key.request_key, &hash, &reply).await?;
        Ok(reply)
    }
}

pub(crate) struct AudioCapture {
    pub device: String,
    pub generation: u64,
    pub rate: u32,
    pub pcm: Vec<u8>,
    pub request_key: String,
    pub diagnostic: bool,
    /// Interim passes answer text without taking the turn; the commit is final.
    pub finalize: bool,
}

pub(crate) trait VoiceCapture {
    async fn transcribe(&self, capture: AudioCapture) -> Result<w::Transcription>;
}

impl VoiceCapture for Host {
    async fn transcribe(&self, capture: AudioCapture) -> Result<w::Transcription> {
        let AudioCapture {
            device,
            generation,
            rate,
            pcm,
            request_key,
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
        let (models, binding, companions) = self
            .call({
                let device = device.clone();
                move |actor| {
                    Box::pin(async move {
                        actor.active(&device, generation)?;
                        let mut db = actor.db.acquire().await?;
                        let mut companions: Vec<w::Companion> =
                            store::list(&mut db, "companion").await?;
                        companions.retain(|companion| {
                            actor
                                .activations
                                .get(companion.id.as_str())
                                .is_some_and(|active| active.device_id == device)
                        });
                        let binding_id = &actor.active(&device, generation)?.companion_id;
                        let selected = companions
                            .iter()
                            .filter(|companion| !diagnostic || &companion.id == binding_id)
                            .find(|companion| {
                                companion
                                    .models
                                    .iter()
                                    .any(|model| model.role == Role::Transcription)
                            })
                            .ok_or_else(|| invalid("no transcription model configured"))?;
                        Ok((
                            actor.models.clone(),
                            actor.selection(selected, Role::Transcription).await?,
                            companions,
                        ))
                    })
                }
            })
            .await?;
        let (selection, connection) = binding;
        let model = models.model(selection, connection).await?;
        let cancel = self.shutdown.child_token();
        let _cancel = cancel.clone().drop_guard();
        let text = transcribe(&models, &model, rate, pcm, &cancel).await?;
        if text.trim().is_empty() {
            return Ok(w::Transcription {
                is_final: finalize,
                ..Default::default()
            });
        }
        if !finalize {
            return Ok(w::Transcription {
                text,
                is_final: false,
                ..Default::default()
            });
        }
        if diagnostic {
            self.call(move |actor| {
                Box::pin(async move {
                    actor.active(&device, generation)?;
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
        let receipt = self
            .call(move |actor| {
                Box::pin(async move {
                    actor.active(&device, generation)?;
                    let mut companions = companions;
                    companions.retain(|companion| {
                        actor
                            .activations
                            .get(companion.id.as_str())
                            .is_some_and(|active| active.device_id == device)
                    });
                    actor.send_group(companions, text, &request_key).await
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
        assert_eq!(tuning.speed(), 1.25);
        assert_eq!(tuning.pitch(), 0.0);
        assert_eq!(tuning.style(), "character style");
        let (voice, tuning) = speech_settings(Some(character), &w::VoiceOverride::default());
        assert_eq!(voice, "character voice");
        assert_eq!(tuning.pitch(), 0.1);
    }
}
