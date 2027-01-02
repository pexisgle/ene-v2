//! One voice through one speech engine: what a companion sounds like, and the
//! engine that makes the sound.
//!
//! Everything an engine's audio is held to - the phrase cache, the budget, the
//! sample rate - is applied here once, so every road to the device carries the
//! same samples at [`WIRE_RATE`].

use super::{RATES, WIRE_RATE};
use crate::actor::{Actor, Host};
use crate::model::{Assignment, Model, SampleStream};
use crate::plugins::Plugins;
use crate::settings::{self, Values};
use anyhow::{Result, ensure};
use ene_core::speech_guide::SpeechGuide;
use ene_rpc::{self as w, SettingValues, model_selection::Role};
use futures_util::{
    FutureExt as _, Stream, StreamExt as _,
    future::{BoxFuture, Shared},
    stream::{BoxStream, once},
};
use parking_lot::Mutex;
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

/// The most audio one sentence or session may cost, in bytes.
const MAX_AUDIO: usize = 12 * 1024 * 1024;

/// The characters a phrase may have and still be worth remembering.
const MAX_PHRASE_CHARS: usize = 12;
/// The samples one remembered phrase may hold: five seconds.
const MAX_PHRASE_SAMPLES: usize = 5 * WIRE_RATE as usize;
/// How many phrases the cache holds.
const MAX_PHRASES: usize = 64;

/// 16-bit mono PCM and the rate it was recorded at, as an engine answers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pcm {
    pub bytes: Vec<u8>,
    pub rate: u32,
}

/// How a companion sounds through one speech model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Voice {
    /// The engine's name for the voice, or empty for its default one.
    pub speaker: String,
    /// What the voice says, by the key its engine declares it under. It may have
    /// travelled from another host, so an engine reads only what it declares.
    pub settings: SettingValues,
}

impl Voice {
    /// The stored voice a companion speaks `model` with, or the engine's own
    /// default one.
    pub(crate) fn of(companion: &w::Companion, model: &str) -> Self {
        let Some(stored) = companion.voices.iter().find(|voice| voice.model == model) else {
            return Self::default();
        };
        Self {
            speaker: stored.voice.clone(),
            settings: stored.settings.clone(),
        }
    }

    /// The same voice at `speed`, when a hook asked for one: speed is a setting
    /// like any other, and an engine that declares none never sends it.
    pub(crate) fn at(mut self, speed: Option<f32>) -> Self {
        if let Some(speed) = speed.filter(|speed| speed.is_finite()) {
            self.settings.insert("speed".into(), speed.to_string());
        }
        self
    }

    /// The engine's name for the voice, or `default` when none was chosen.
    pub(crate) fn speaker_or<'a>(&'a self, default: &'a str) -> &'a str {
        match self.speaker.trim() {
            "" => default,
            speaker => speaker,
        }
    }

    /// How a reply spoken in this voice is written.
    pub(crate) fn guide(&self) -> SpeechGuide {
        let declared = guide_settings();
        let values = Values::of(&declared, &self.settings);
        SpeechGuide::new(values.text("speech_guide"), values.text("speech_markup"))
    }
}

/// What every voice may say whatever its engine reads: how the dialogue model
/// writes for it, and what the listener is not shown of that.
pub(crate) fn guide_settings() -> [w::SettingField; 2] {
    [
        settings::text(
            "speech_guide",
            "発言の書き方の指示（対話モデルに渡す）",
            ene_core::speech_guide::PLAIN_TEXT,
        ),
        w::SettingField {
            description: "音声では読み上げられ、画面には出ません。".into(),
            ..settings::text(
                "speech_markup",
                "表示から除く書き方（angle・square・emoji をカンマ区切り）",
                "",
            )
        },
    ]
}

/// What a companion needs to speak, read on the actor.
#[derive(Clone)]
pub(crate) struct SpeechSetup {
    pub(crate) companion: String,
    /// The synthesis model, which opening reaches.
    pub(crate) assignment: Assignment,
    pub(crate) voice: Voice,
}

/// A speaker being prepared, shared by whoever will speak with it: `None` when
/// it could not be. Once nobody holds it, the work stops.
pub(crate) type Preparing = Shared<BoxFuture<'static, Option<Arc<Speaker>>>>;

impl SpeechSetup {
    /// Reads what a companion needs to speak, or `None` when it has no speech
    /// model.
    pub(crate) async fn read(actor: &mut Actor, companion: &str) -> Result<Option<Self>> {
        let companion = actor.companion(companion).await?;
        let Ok(assignment) = actor.assigned(Some(&companion), Role::Synthesis).await else {
            return Ok(None);
        };
        Ok(Some(Self {
            voice: Voice::of(&companion, &assignment.selection.model),
            companion: companion.id,
            assignment,
        }))
    }

    /// Resolves the engine this companion speaks with, and loads its style.
    pub(crate) async fn warm(&self) -> Result<Model> {
        let model = self.assignment.open().await?;
        model.warm(&self.voice).await;
        Ok(model)
    }

    /// Starts preparing the speaker beside whatever its caller does next.
    pub(crate) fn prepare(self, host: &Host) -> Preparing {
        let (plugins, phrases) = (host.plugins.clone(), Arc::clone(&host.phrases));
        let work = AbortOnDropHandle::new(tokio::spawn(async move {
            self.speaker(&plugins, phrases)
                .await
                .inspect_err(|error| tracing::debug!(%error, "the speech engine was not prepared"))
                .ok()
                .map(Arc::new)
        }));
        async move { work.await.ok().flatten() }.boxed().shared()
    }

    /// The engine ready to speak, at the speed a `before_speech` hook asked for.
    async fn speaker(self, plugins: &Plugins, phrases: Arc<PhraseCache>) -> Result<Speaker> {
        let hook = plugins.before_speech(&self.companion);
        let (speed, model) = tokio::join!(hook, self.warm());
        Ok(Speaker {
            model: model?,
            voice: self.voice.at(speed),
            phrases,
        })
    }
}

/// An engine ready to speak in one voice, and the phrases the host has already
/// heard it say.
pub(crate) struct Speaker {
    model: Model,
    voice: Voice,
    phrases: Arc<PhraseCache>,
}

/// Speech as it arrives, at [`WIRE_RATE`].
pub(crate) type Samples<'a> = BoxStream<'a, Result<Vec<f32>>>;

impl Speaker {
    /// One sentence. A short phrase this voice has already said is remembered,
    /// so repeating it costs the engine nothing.
    pub(crate) fn say<'a>(&'a self, text: &'a str) -> Samples<'a> {
        if text.trim().chars().count() > MAX_PHRASE_CHARS {
            return self.synthesize(text);
        }
        let phrase = Phrase {
            selection: self.model.selection.clone(),
            provider: self.model.provider.clone(),
            voice: self.voice.clone(),
            text: text.trim().to_owned(),
        };
        match self.phrases.get(&phrase) {
            Some(samples) => once(async { Ok(samples) }).boxed(),
            None => self.remember(phrase, text).boxed(),
        }
    }

    /// One sentence, straight from the engine.
    pub(crate) fn synthesize<'a>(&'a self, text: &'a str) -> Samples<'a> {
        converted(self.model.samples(text, &self.voice))
    }

    /// One phrase from the engine, kept once all of it was heard.
    fn remember<'a>(
        &'a self,
        phrase: Phrase,
        text: &'a str,
    ) -> impl Stream<Item = Result<Vec<f32>>> + 'a {
        async_stream::try_stream! {
            let mut whole = Vec::new();
            let mut pieces = self.synthesize(text);
            while let Some(samples) = pieces.next().await {
                let samples = samples?;
                whole.extend_from_slice(&samples);
                yield samples;
            }
            self.phrases.insert(phrase, whole);
        }
    }

    /// Whether the engine takes a whole utterance as it is written.
    pub(crate) fn converses(&self) -> bool {
        self.model.converses()
    }

    /// A whole utterance, told as its `sentences` are written.
    pub(crate) fn converse(&self, sentences: mpsc::UnboundedReceiver<String>) -> Samples<'_> {
        converted(self.model.converse(sentences, &self.voice))
    }
}

/// An engine's audio as samples at [`WIRE_RATE`], within the budget.
///
/// One resampler reads the whole stream, whatever rate its pieces arrive at, so
/// a sentence never changes its pitch halfway through.
fn converted(mut audio: SampleStream<'_>) -> Samples<'_> {
    async_stream::try_stream! {
        let mut resampler = ene_rpc::pcm::StreamingResampler::new(WIRE_RATE);
        let mut spoken = 0;
        while let Some(pcm) = audio.next().await {
            let pcm = pcm?;
            spoken += pcm.bytes.len();
            check(&pcm, spoken)?;
            yield resampler.push(pcm.rate, &ene_rpc::pcm::decode(&pcm.bytes))?;
        }
        yield resampler.finish()?;
    }
    .boxed()
}

/// The rules every piece of engine audio is held to; `spoken` counts the bytes
/// up to its end.
fn check(pcm: &Pcm, spoken: usize) -> Result<()> {
    ensure!(
        pcm.bytes.len().is_multiple_of(2) && RATES.contains(&pcm.rate),
        "invalid speech audio"
    );
    ensure!(spoken <= MAX_AUDIO, "speech exceeds audio budget");
    Ok(())
}

/// Everything that decides how one short phrase sounds.
#[derive(Clone, PartialEq)]
struct Phrase {
    selection: w::ModelSelection,
    provider: w::ModelProvider,
    voice: Voice,
    text: String,
}

/// The short phrases this host said last, the latest one at the back.
#[derive(Default)]
pub(crate) struct PhraseCache(Mutex<VecDeque<(Phrase, Vec<f32>)>>);

impl PhraseCache {
    fn get(&self, phrase: &Phrase) -> Option<Vec<f32>> {
        let mut said = self.0.lock();
        let place = said.iter().position(|(known, _)| known == phrase)?;
        let entry = said.remove(place)?;
        let samples = entry.1.clone();
        said.push_back(entry);
        Some(samples)
    }

    fn insert(&self, phrase: Phrase, samples: Vec<f32>) {
        if samples.len() > MAX_PHRASE_SAMPLES {
            return;
        }
        let mut said = self.0.lock();
        if said.len() == MAX_PHRASES {
            said.pop_front();
        }
        said.push_back((phrase, samples));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::answers;

    /// A hook's speed is a setting like any other, and one that answers nonsense
    /// leaves the speed the voice had.
    #[test]
    fn a_hooks_speed_replaces_the_voices_own() {
        let voice = Voice::default().at(Some(1.25));
        assert_eq!(voice.settings, answers(&[("speed", "1.25")]));
        assert_eq!(voice.clone().at(None), voice);
        assert_eq!(voice.clone().at(Some(f32::NAN)), voice);
    }

    /// A voice that says nothing of how it is written asks for plain text, since
    /// its engine reads every symbol aloud.
    #[test]
    fn a_voice_asks_for_plain_text_until_it_says_otherwise() {
        assert_eq!(Voice::default().guide(), SpeechGuide::default());
        let marked = Voice {
            settings: answers(&[
                ("speech_guide", "[laughs] で笑う"),
                ("speech_markup", "square"),
            ]),
            ..Default::default()
        };
        assert_eq!(
            marked.guide(),
            SpeechGuide::new("[laughs] で笑う", "square")
        );
    }

    fn phrase(index: usize) -> Phrase {
        Phrase {
            selection: w::ModelSelection::default(),
            provider: w::ModelProvider::default(),
            voice: Voice::default(),
            text: format!("phrase {index}"),
        }
    }

    #[test]
    fn a_remembered_phrase_answers_for_its_own_voice_alone() {
        let cache = PhraseCache::default();
        cache.insert(phrase(0), vec![0.5]);
        assert_eq!(cache.get(&phrase(0)), Some(vec![0.5]));
        let other = Phrase {
            voice: Voice::default().at(Some(1.25)),
            ..phrase(0)
        };
        assert_eq!(cache.get(&other), None);
    }

    #[test]
    fn the_cache_drops_the_phrase_it_used_longest_ago() {
        let cache = PhraseCache::default();
        for index in 0..MAX_PHRASES {
            cache.insert(phrase(index), Vec::new());
        }
        // Using the first phrase makes the second one the oldest instead.
        assert!(cache.get(&phrase(0)).is_some());
        cache.insert(phrase(MAX_PHRASES), Vec::new());
        assert!(cache.get(&phrase(0)).is_some());
        assert!(cache.get(&phrase(1)).is_none());
        assert!(cache.get(&phrase(MAX_PHRASES)).is_some());
    }
}
