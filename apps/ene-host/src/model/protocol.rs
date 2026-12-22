//! How a model is spoken to: one role each, decided once when it is resolved.
//!
//! Every way of speaking the host knows is one arm here - a server Rig reaches,
//! a VOICEVOX engine, a plugin's own process - and everything that uses a model
//! asks its protocol instead of asking which provider serves it. A role an arm
//! does not serve is refused with the word the host has always refused it with.

mod hearing;
mod rig;

pub(crate) use hearing::Hearing;
pub(crate) use rig::{Rig, route};

use crate::{
    error::{denied, invalid},
    model::Model,
    plugins::{PluginProvider, SpeechStream},
    voice::Tuning,
    voice::voicevox::{self, Engine, SynthGate, SynthHints},
};
use anyhow::Result;
use ene_rpc::VoiceCatalog;
use futures_util::Stream;
use rig_core::completion::{CompletionRequest, CompletionResponse};
use std::{future::Future, pin::Pin};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The PCM a speech engine yields as it produces it: 16-bit mono samples and
/// the rate they were spoken at.
pub(super) type SampleStream<'a> = Pin<Box<dyn Stream<Item = Result<(Vec<u8>, u32)>> + Send + 'a>>;

/// What one sentence of speech is asked for with: the speaker, the tuning its
/// engine reads, and where the sentence sits in the longer utterance.
#[derive(Clone, Copy)]
pub(crate) struct SpeechParams<'a> {
    pub(crate) voice: &'a str,
    pub(crate) tuning: &'a Tuning,
    pub(crate) hints: SynthHints,
}

pub(crate) enum Protocol {
    /// A server Rig reaches: a provider it knows natively, or any server on
    /// OpenAI's protocol.
    Rig(Box<Rig>),
    /// A VOICEVOX-compatible speech engine.
    Voicevox(Engine),
    /// A plugin's own JSON-RPC process.
    Plugin(PluginProvider),
}

impl Protocol {
    /// The name a trace reports this way of speaking by.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Rig(rig) => rig.name(),
            Self::Voicevox(_) => "voicevox",
            Self::Plugin(_) => "plugin",
        }
    }

    /// One turn's reply, forwarding text deltas as they arrive when a listener
    /// is listening.
    pub(crate) async fn reply(
        &self,
        model: &Model,
        request: &CompletionRequest,
        progress: Option<&mpsc::Sender<Option<String>>>,
    ) -> Result<CompletionResponse> {
        match self {
            Self::Rig(rig) => rig.reply(model, request, progress).await,
            Self::Plugin(plugin) => {
                plugin
                    .generate(&model.selection.model, request, progress)
                    .await
            }
            Self::Voicevox(_) => Err(invalid("role requires a language model")),
        }
    }

    /// Embeds `inputs`: `query` is set for a search query, which some models
    /// expect worded apart from the documents it is compared with, and
    /// `pinned` is the width the operator asked for, when they asked for one.
    pub(crate) async fn embed(
        &self,
        model: &Model,
        inputs: Vec<String>,
        query: bool,
        pinned: Option<usize>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f64>>> {
        match self {
            Self::Rig(rig) => rig.embed(model, inputs, query, pinned, cancel).await,
            Self::Plugin(plugin) => {
                plugin
                    .embed(&model.selection.model, inputs, pinned.unwrap_or(0), cancel)
                    .await
            }
            Self::Voicevox(_) => Err(invalid("role requires an embedding model")),
        }
    }

    /// One sentence of speech as the engine produces it.
    ///
    /// `gate` is the wait the caller holds the sentence's synthesis behind:
    /// whatever an engine prepares before it synthesizes runs at once, and only
    /// the synthesis waits.
    pub(crate) fn samples<'a>(
        &'a self,
        model: &'a Model,
        text: &'a str,
        params: SpeechParams<'a>,
        gate: Option<SynthGate>,
        cancel: &'a CancellationToken,
    ) -> SampleStream<'a> {
        match self {
            Self::Rig(rig) => rig.samples(model, text, params, gate, cancel),
            // The engine holds its own request behind the gate, so its audio
            // query runs while the previous sentence still plays.
            Self::Voicevox(_) => Box::pin(voicevox::synthesize_stream_gated(
                model, text, params, gate, cancel,
            )),
            // A plugin answers a sentence in full, with nothing to stream.
            Self::Plugin(plugin) => buffered(
                gate,
                cancel,
                plugin.synthesize(
                    &model.selection.model,
                    params.voice,
                    text,
                    params.tuning,
                    cancel,
                ),
            ),
        }
    }

    /// The session one utterance is spoken through, for an engine that speaks
    /// it as it goes; `None` for one that answers a sentence at a time.
    pub(crate) async fn session(
        &self,
        model: &Model,
        voice: &str,
        tuning: &Tuning,
        cancel: &CancellationToken,
    ) -> Option<SpeechStream> {
        let Self::Plugin(plugin) = self else {
            return None;
        };
        if !plugin.streams_speech() {
            return None;
        }
        match plugin
            .open_speech(&model.selection.model, voice, tuning, cancel)
            .await
        {
            Ok(stream) => Some(stream),
            Err(error) => {
                // The engine's answer may quote the request, which carries the
                // character's words, so only the failure itself reaches the log.
                tracing::debug!(%error, "the speech engine opened no session");
                None
            }
        }
    }

    pub(crate) async fn transcribe(
        &self,
        model: &Model,
        pcm: &[u8],
        cancel: &CancellationToken,
    ) -> Result<String> {
        match self {
            Self::Rig(rig) => rig.transcribe(model, pcm, cancel).await,
            Self::Plugin(plugin) => {
                plugin
                    .transcribe(
                        &model.selection.model,
                        transcription_wav(pcm)?,
                        language_of(model),
                        cancel,
                    )
                    .await
            }
            Self::Voicevox(_) => Err(invalid("role requires a transcription model")),
        }
    }

    /// The speakers this engine offers and the settings a voice may carry.
    pub(crate) async fn voices(&self, model: &Model) -> Result<VoiceCatalog> {
        Ok(match self {
            Self::Rig(rig) => rig.voices(),
            Self::Voicevox(_) => VoiceCatalog {
                voices: voicevox::voices(model).await?,
                speed: true,
                settings: voicevox::settings(),
                ..Default::default()
            },
            Self::Plugin(_) => VoiceCatalog {
                custom_voice: true,
                speed: true,
                ..Default::default()
            },
        })
    }

    pub(crate) async fn models(&self, model: &Model) -> Result<Vec<String>> {
        match self {
            Self::Rig(rig) => rig.models(model).await,
            // An engine is its one model; its speakers are voices.
            Self::Voicevox(_) => Ok(vec!["voicevox".into()]),
            Self::Plugin(plugin) => plugin.models().await,
        }
    }

    /// Loads what this engine's first sentence would otherwise wait for: the
    /// style a VOICEVOX engine keeps loaded, and nothing at all for an engine
    /// that starts speaking on its own.
    pub(crate) async fn warm(&self, model: &Model, voice: &str) {
        let Self::Voicevox(engine) = self else {
            return;
        };
        if let Err(error) = engine.warm_speaker(model, voice).await {
            tracing::debug!(%error, "the speech engine did not load its style");
        }
    }
}

/// Waits for the caller's gate to open, unless the turn is cancelled first.
pub(crate) async fn await_gate(gate: Option<SynthGate>, cancel: &CancellationToken) -> Result<()> {
    let Some(gate) = gate else {
        return Ok(());
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(denied("speech cancelled")),
        () = gate => Ok(()),
    }
}

/// One sentence an engine answers in full: the caller's gate first, then the
/// whole clip, or nothing at all when the turn is cancelled meanwhile.
pub(super) fn buffered<'a>(
    gate: Option<SynthGate>,
    cancel: &'a CancellationToken,
    clip: impl Future<Output = Result<(Vec<u8>, u32)>> + Send + 'a,
) -> SampleStream<'a> {
    Box::pin(async_stream::try_stream! {
        await_gate(gate, cancel).await?;
        let answered = tokio::select! {
            () = cancel.cancelled() => None,
            clip = clip => Some(clip),
        };
        match answered {
            Some(clip) => yield clip?,
            None => Err(denied("speech cancelled"))?,
        }
    })
}

/// PCM as the WAV a transcription engine takes, heard at the rate one is
/// captured at.
pub(super) fn transcription_wav(pcm: &[u8]) -> Result<Vec<u8>> {
    crate::voice::wav::encode_wav(crate::voice::TRANSCRIPTION_RATE, pcm)
}

/// The language a model hears a recording in, when its assignment names one.
pub(super) fn language_of(model: &Model) -> Option<String> {
    model.params.language().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Models;
    use ene_rpc::{Connection, ModelSelection, ProviderKind, model_selection::Role};

    /// The refusal a role that no engine of this model's kind serves answers
    /// with, which is the word the host has always refused it with.
    async fn refused(model: &Model, role: &str) -> Option<String> {
        let cancel = CancellationToken::new();
        let error = match role {
            "language" => model
                .protocol
                .reply(model, &CompletionRequest::new("hi"), None)
                .await
                .err(),
            "embedding" => model
                .protocol
                .embed(model, vec!["hi".into()], false, None, &cancel)
                .await
                .err(),
            _ => model
                .protocol
                .transcribe(model, &[0, 0], &cancel)
                .await
                .err(),
        };
        error.map(|error| error.to_string())
    }

    /// A VOICEVOX engine speaks one sentence of Japanese and nothing else: the
    /// roles it does not serve are refused, rather than attempted.
    #[tokio::test]
    async fn a_role_an_implementation_does_not_serve_is_refused() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
        let models = Models::new(db, state.path().to_owned())?;
        let connection = Connection {
            id: "engine".into(),
            adapter: "voicevox".into(),
            endpoint: "http://127.0.0.1:50021".into(),
            enabled: true,
            kind: ProviderKind::Model.into(),
            ..Default::default()
        };
        let model = models
            .model(
                ModelSelection {
                    role: Role::Synthesis.into(),
                    connection_id: connection.id.clone(),
                    model: "3".into(),
                    ..Default::default()
                },
                connection,
            )
            .await?;
        assert_eq!(
            refused(&model, "language").await,
            Some("role requires a language model".to_owned())
        );
        assert_eq!(
            refused(&model, "embedding").await,
            Some("role requires an embedding model".to_owned())
        );
        assert_eq!(
            refused(&model, "transcription").await,
            Some("role requires a transcription model".to_owned())
        );
        // The role it does serve is the engine's own.
        assert_eq!(model.protocol.name(), "voicevox");
        assert_eq!(
            model.protocol.models(&model).await?.as_slice(),
            ["voicevox"]
        );
        Ok(())
    }
}
