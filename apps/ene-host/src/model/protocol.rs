//! How a model is spoken to: one role each, decided once when it is resolved.

mod hearing;
mod raw;
mod rig;
mod speaking;

pub(crate) use raw::Raw;
pub(crate) use rig::Rig;
pub(crate) use speaking::speech_settings;

use crate::{
    error::invalid,
    model::{Settings, server::Server},
    voice::{Pcm, Voice, voicevox, wav},
};
use anyhow::Result;
use ene_rpc::VoiceInfo;
use futures_util::stream::{BoxStream, once};
use rig_core::completion::{CompletionRequest, CompletionResponse};
use tokio::sync::mpsc;

/// The PCM a speech engine yields as it produces it, at whatever rate it was
/// recorded.
pub(crate) type SampleStream<'a> = BoxStream<'a, Result<Pcm>>;

#[derive(Clone)]
pub(crate) enum Protocol {
    Rig(Box<Rig>),
    /// A VOICEVOX-compatible speech engine.
    Voicevox(Server),
    /// A server that takes a bare recording and answers its words.
    Raw(Raw),
}

fn needs<T>(message: &'static str) -> Result<T> {
    Err(invalid(message))
}

impl Protocol {
    /// One generation, forwarding its text as it arrives when a listener is
    /// listening.
    pub(crate) async fn reply(
        &self,
        model: &str,
        request: &CompletionRequest,
        written: Option<&mpsc::UnboundedSender<String>>,
    ) -> Result<CompletionResponse> {
        match self {
            Self::Rig(rig) => rig.reply(model, request, written).await,
            Self::Voicevox(_) | Self::Raw(_) => needs("role requires a language model"),
        }
    }

    /// Embeds `inputs`: `query` is set for a search query, and `pinned` is the
    /// width the operator asked for, when they asked for one.
    pub(crate) async fn embed(
        &self,
        model: &str,
        inputs: Vec<String>,
        query: bool,
        pinned: Option<usize>,
    ) -> Result<Vec<Vec<f64>>> {
        match self {
            Self::Rig(rig) => rig.embed(model, inputs, query, pinned).await,
            Self::Voicevox(_) | Self::Raw(_) => needs("role requires an embedding model"),
        }
    }

    /// One sentence of speech, in the pieces the engine produces it in.
    pub(crate) fn samples<'a>(
        &'a self,
        model: &'a str,
        settings: &'a Settings,
        text: &'a str,
        voice: &'a Voice,
    ) -> SampleStream<'a> {
        match self {
            Self::Rig(rig) => rig.samples(model, settings, text, voice),
            Self::Voicevox(server) => wav::stream(voicevox::synthesize(server, text, voice)),
            Self::Raw(_) => Box::pin(once(async { needs("role requires a speech model") })),
        }
    }

    /// Whether the engine takes a whole utterance as it is written, which
    /// [`Self::converse`] then tells it.
    pub(crate) fn converses(&self) -> bool {
        matches!(self, Self::Rig(rig) if rig.converses())
    }

    /// A whole utterance, told as its `sentences` are written and heard as the
    /// engine speaks it.
    pub(crate) fn converse<'a>(
        &'a self,
        model: &'a str,
        settings: &'a Settings,
        sentences: mpsc::UnboundedReceiver<String>,
        voice: &'a Voice,
    ) -> SampleStream<'a> {
        match self {
            Self::Rig(rig) => rig.converse(model, settings, sentences, voice),
            Self::Voicevox(_) | Self::Raw(_) => Box::pin(once(async {
                needs("the engine speaks one sentence at a time")
            })),
        }
    }

    /// What was said in `pcm`, which every engine takes as a WAV.
    pub(crate) async fn transcribe(
        &self,
        model: &str,
        settings: &Settings,
        pcm: &[u8],
    ) -> Result<String> {
        let wav = wav::encode_wav(crate::voice::TRANSCRIPTION_RATE, pcm);
        match self {
            Self::Rig(rig) => rig.transcribe(model, settings, wav).await,
            Self::Raw(raw) => raw.transcribe(wav).await,
            Self::Voicevox(_) => needs("role requires a transcription model"),
        }
    }

    /// The speakers the server names, which no engine but VOICEVOX does.
    pub(crate) async fn voices(&self) -> Result<Vec<VoiceInfo>> {
        match self {
            Self::Voicevox(server) => voicevox::voices(server).await,
            Self::Rig(_) | Self::Raw(_) => Ok(Vec::new()),
        }
    }

    /// The model ids the server offers.
    pub(crate) async fn models(&self) -> Result<Vec<String>> {
        match self {
            Self::Rig(rig) => rig.models().await,
            // An engine is its one model; its speakers are voices.
            Self::Voicevox(_) => Ok(vec!["voicevox".into()]),
            Self::Raw(_) => needs("this server lists no models"),
        }
    }

    /// Loads the style one voice needs before the first sentence arrives.
    pub(crate) async fn warm(&self, voice: &Voice) {
        let Self::Voicevox(server) = self else {
            return;
        };
        if let Err(error) = voicevox::warm(server, voice).await {
            tracing::debug!(%error, "the speech engine did not load its style");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{connection_to, models, provider as model_provider, refusal, selection};
    use ene_rpc::model_selection::Role;

    /// A VOICEVOX engine speaks one sentence of Japanese and nothing else: the roles
    /// it does not serve are refused, rather than attempted.
    #[tokio::test]
    async fn a_role_an_implementation_does_not_serve_is_refused() -> Result<()> {
        let models = models().await?;
        let connection = connection_to(
            "engine",
            model_provider("voicevox", "http://127.0.0.1:50021"),
        );
        let model = models
            .model(selection(Role::Synthesis, &connection.id, "3"), connection)
            .await?;
        let (engine, id) = (&model.protocol, &*model.selection.model);
        let prompt = CompletionRequest::new("hi");
        let refused = [
            engine.reply(id, &prompt, None).await.map(drop),
            engine
                .embed(id, vec!["hi".into()], false, None)
                .await
                .map(drop),
            engine
                .transcribe(id, &model.settings, &[0, 0])
                .await
                .map(drop),
        ];
        assert_eq!(
            refused.map(refusal),
            [
                "role requires a language model",
                "role requires an embedding model",
                "role requires a transcription model",
            ]
        );
        assert_eq!(engine.models().await?, ["voicevox"]);
        Ok(())
    }
}
