//! Synthesis: one call per sentence, normalized to the wire rate.
//!
//! An engine that answers as it synthesizes starts a sentence playing before it
//! has finished it. A short spoken phrase - an acknowledgement, a greeting - is
//! answered from a process-local cache instead, which costs no round-trip at
//! all. Which engine answers, and how it frames its audio, is the model's
//! protocol's business; what every sentence is held to - the phrase cache, the
//! audio budget, the wait behind the sentence that is still playing - is here.

use super::Tuning;
use crate::model::{Model, protocol::SpeechParams};
use anyhow::{Result, ensure};
use futures_util::{Stream, StreamExt};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

/// Asks the configured engine for one sentence of speech.
///
/// The answer is 16-bit mono PCM at the engine's own rate; the caller converts
/// it to the wire rate once per utterance.
pub(crate) async fn synthesize(
    model: &Model,
    text: &str,
    voice: String,
    tuning: &Tuning,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, u32)> {
    let stream = samples(
        model,
        text,
        SpeechParams {
            voice: &voice,
            tuning,
            hints: super::voicevox::SynthHints::default(),
        },
        None,
        None,
        cancel,
    );
    tokio::pin!(stream);
    let mut clip = Vec::new();
    let mut rate = 0;
    while let Some(part) = stream.next().await {
        let (pcm, source_rate) = part?;
        rate = source_rate;
        clip.extend(pcm);
    }
    ensure!(rate != 0, "provider returned no audio");
    Ok((clip, rate))
}

/// PCM an engine yields before the rest of this sentence has been synthesized.
///
/// `gate` is the wait a caller holds `sentence`'s synthesis behind: everything
/// an engine prepares before it synthesizes - a VOICEVOX audio query, the
/// request itself - runs at once, and only the synthesis waits. An engine that
/// answers from the phrase cache waits for nothing at all. `cache_hit` is
/// raised when the audio came from the phrase cache instead of the engine.
pub(super) fn samples<'a>(
    model: &'a Model,
    sentence: &'a str,
    params: SpeechParams<'a>,
    cache_hit: Option<&'a AtomicBool>,
    gate: Option<super::voicevox::SynthGate>,
    cancel: &'a CancellationToken,
) -> impl Stream<Item = Result<(Vec<u8>, u32)>> + 'a {
    async_stream::try_stream! {
        let key = phrase_key(model, sentence, params);
        let remembered = match &key {
            Some(key) => cached_phrase(key),
            None => None,
        };
        if let Some((pcm, rate)) = remembered {
            if let Some(flag) = cache_hit {
                flag.store(true, Ordering::Relaxed);
            }
            yield (pcm, rate);
        } else {
            let mut parts = model.protocol.samples(model, sentence, params, gate, cancel);
            let mut collector = Collector::new(key);
            let mut rate = 0;
            let mut total = 0;
            loop {
                let part = tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    part = parts.next() => part,
                };
                let Some(part) = part else {
                    if cancel.is_cancelled() {
                        Err(crate::error::denied("speech cancelled"))?;
                    }
                    break;
                };
                let (pcm, source_rate) = part?;
                total += pcm.len();
                // The macro cannot rewrite a check inside a nested macro, so
                // the audio budget is a plain comparison here.
                if total > MAX_AUDIO {
                    Err(anyhow::anyhow!("speech exceeds audio budget"))?;
                }
                rate = source_rate;
                collector.push(&pcm);
                yield (pcm, source_rate);
            }
            collector.remember(rate);
        }
    }
}

pub(crate) const MAX_AUDIO: usize = 12 * 1024 * 1024;

/// The characters a phrase may have and still be worth remembering.
const SHORT_PHRASE_CHARS: usize = 12;
/// The samples one remembered phrase may hold.
const MAX_PHRASE_BYTES: usize = 256 * 1024;
/// The entries and the bytes the cache holds before its oldest one goes.
const MAX_ENTRIES: usize = 64;
const MAX_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Everything that decides what a phrase's samples are.
///
/// The hints are part of it: they decide the silence an engine leaves around a
/// chunk, so the same words in another place of the sentence are other samples.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PhraseKey {
    endpoint: String,
    model: String,
    voice: String,
    speed_bits: u32,
    params: String,
    first_chunk: bool,
    final_chunk: bool,
    text: String,
}

/// One phrase's samples, and when they were last used.
struct CachedPhrase {
    pcm: Vec<u8>,
    rate: u32,
    used: u64,
}

/// The short phrases this process has already synthesized.
#[derive(Default)]
struct PhraseCache {
    entries: HashMap<PhraseKey, CachedPhrase>,
    bytes: usize,
    uses: u64,
}

impl PhraseCache {
    /// The phrase's samples, if this process already synthesized them.
    fn get(&mut self, key: &PhraseKey) -> Option<(Vec<u8>, u32)> {
        self.uses += 1;
        let used = self.uses;
        let phrase = self.entries.get_mut(key)?;
        phrase.used = used;
        Some((phrase.pcm.clone(), phrase.rate))
    }

    /// Remembers one finished phrase, dropping the ones used longest ago when
    /// the cache is full.
    fn insert(&mut self, key: PhraseKey, pcm: Vec<u8>, rate: u32) {
        if pcm.is_empty() || pcm.len() > MAX_PHRASE_BYTES || rate == 0 {
            return;
        }
        self.uses += 1;
        let used = self.uses;
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous.pcm.len());
        }
        self.bytes += pcm.len();
        self.entries.insert(key, CachedPhrase { pcm, rate, used });
        self.evict();
    }

    /// Forgets every remembered phrase, so a test sees an empty cache.
    #[cfg(test)]
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    /// Drops the least recently used phrases until the cache fits its budget.
    fn evict(&mut self) {
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_CACHE_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, phrase)| phrase.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(phrase) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(phrase.pcm.len());
            }
        }
    }
}

fn phrase_cache() -> &'static Mutex<PhraseCache> {
    static CACHE: OnceLock<Mutex<PhraseCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// The key a short phrase is remembered under, or `None` when it is too long to
/// be worth remembering.
fn phrase_key(model: &Model, text: &str, params: SpeechParams<'_>) -> Option<PhraseKey> {
    let text = text.trim();
    if text.chars().count() > SHORT_PHRASE_CHARS {
        return None;
    }
    Some(PhraseKey {
        endpoint: model.endpoint.clone(),
        model: model.selection.model.clone(),
        voice: params.voice.trim().to_owned(),
        speed_bits: params.tuning.speed.to_bits(),
        params: serde_json::Value::Object(params.tuning.params.clone()).to_string(),
        first_chunk: params.hints.first_chunk,
        final_chunk: params.hints.final_chunk,
        text: text.to_owned(),
    })
}

fn cached_phrase(key: &PhraseKey) -> Option<(Vec<u8>, u32)> {
    phrase_cache().lock().get(key)
}

fn remember_phrase(key: PhraseKey, pcm: Vec<u8>, rate: u32) {
    phrase_cache().lock().insert(key, pcm, rate);
}

/// Forgets every remembered phrase, so a test sees an empty cache.
#[cfg(test)]
pub(crate) fn clear_phrase_cache() {
    phrase_cache().lock().clear();
}

/// Gathers one short phrase's samples so a repetition costs no round-trip.
struct Collector {
    key: Option<PhraseKey>,
    pcm: Vec<u8>,
}

impl Collector {
    fn new(key: Option<PhraseKey>) -> Self {
        Self {
            key,
            pcm: Vec::new(),
        }
    }

    /// Keeps the pieces as they arrive; a phrase that outgrows the budget is
    /// forgotten rather than held.
    fn push(&mut self, pcm: &[u8]) {
        if self.key.is_none() {
            return;
        }
        if self.pcm.len() + pcm.len() > MAX_PHRASE_BYTES {
            self.key = None;
            self.pcm = Vec::new();
            return;
        }
        self.pcm.extend_from_slice(pcm);
    }

    /// Remembers the finished phrase, when it stayed short.
    fn remember(self, rate: u32) {
        if let Some(key) = self.key {
            remember_phrase(key, self.pcm, rate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
    use serde_json::Value;
    use std::sync::{Arc, atomic::AtomicUsize};
    use std::time::Duration;

    /// The rate every speech answer is normalized to.
    const RATE: u32 = super::super::WIRE_RATE;
    /// A phrase short enough to remember.
    const PHRASE: &str = "\u{3046}\u{3093}\u{ff01}";
    /// A phrase too long to be worth remembering.
    const LONG_PHRASE: &str = "\u{3053}\u{308c}\u{306f}\u{899a}\u{3048}\u{308b}\u{306b}\u{306f}\u{9577}\u{3059}\u{304e}\u{308b}\u{6587}\u{3067}\u{3059}";

    #[test]
    fn tuning_keeps_the_speed_the_engines_accept() {
        let tuning = Tuning::default().with_speed(3.0);
        assert_eq!(tuning.speed, 1.0);
        let tuning = Tuning::default().with_speed(1.25);
        assert_eq!(tuning.speed, 1.25);
    }

    /// A key of its own, so the cache tests never share an entry.
    fn key(index: usize) -> PhraseKey {
        PhraseKey {
            endpoint: "http://engine".into(),
            model: "fixture".into(),
            voice: "fixture-voice".into(),
            speed_bits: 1.0_f32.to_bits(),
            params: "{}".into(),
            first_chunk: false,
            final_chunk: false,
            text: format!("phrase {index}"),
        }
    }

    #[test]
    fn a_remembered_phrase_answers_until_it_is_forgotten() {
        let mut cache = PhraseCache::default();
        let remembered = key(0);
        assert!(cache.get(&remembered).is_none());
        cache.insert(remembered.clone(), vec![1, 0, 2, 0], RATE);
        assert_eq!(cache.get(&remembered), Some((vec![1, 0, 2, 0], RATE)));
        // A different tuning is a different phrase.
        let mut other = remembered.clone();
        other.speed_bits = 1.5_f32.to_bits();
        assert!(cache.get(&other).is_none());
        cache.clear();
        assert!(cache.get(&remembered).is_none());
    }

    #[test]
    fn the_cache_drops_the_phrase_it_used_longest_ago() {
        let mut cache = PhraseCache::default();
        for index in 0..MAX_ENTRIES {
            cache.insert(key(index), vec![0; 64], RATE);
        }
        // Using the first phrase makes the second one the oldest instead.
        assert!(cache.get(&key(0)).is_some());
        cache.insert(key(MAX_ENTRIES), vec![0; 64], RATE);
        assert!(cache.get(&key(0)).is_some());
        assert!(cache.get(&key(1)).is_none());
        assert!(cache.get(&key(MAX_ENTRIES)).is_some());
    }

    #[test]
    fn the_cache_never_holds_more_than_its_budget() {
        let mut cache = PhraseCache::default();
        for index in 0..MAX_ENTRIES {
            cache.insert(key(index), vec![0; MAX_PHRASE_BYTES], RATE);
        }
        assert!(cache.entries.len() <= MAX_ENTRIES);
        assert!(cache.bytes <= MAX_CACHE_BYTES);
        // A phrase longer than the budget is not remembered at all.
        cache.insert(key(MAX_ENTRIES + 1), vec![0; MAX_PHRASE_BYTES + 2], RATE);
        assert!(cache.get(&key(MAX_ENTRIES + 1)).is_none());
    }

    /// Serves `router` on a loopback port and answers its base URL.
    async fn serve(
        router: Router,
    ) -> Result<(
        String,
        tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
    )> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let served = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, router).await
        }));
        Ok((endpoint, served))
    }

    /// The synthesis model one fixture server speaks through.
    async fn model(state: &std::path::Path, endpoint: &str, params: &str) -> Result<Model> {
        let db = crate::store::open(state).await?;
        let models = crate::model::Models::new(db, state.to_owned())?;
        let connection = ene_rpc::Connection {
            id: "fixture".into(),
            name: "fixture".into(),
            endpoint: endpoint.into(),
            adapter: "openai-compatible".into(),
            enabled: true,
            kind: ene_rpc::ProviderKind::Model.into(),
            ..Default::default()
        };
        let selection = ene_rpc::ModelSelection {
            role: ene_rpc::model_selection::Role::Synthesis.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
            params_json: params.into(),
            ..Default::default()
        };
        models.model(selection, connection).await
    }

    /// Reads one sentence as the whole clip it makes up.
    async fn clip(
        model: &Model,
        text: &str,
        tuning: &Tuning,
        cache_hit: Option<&AtomicBool>,
    ) -> Result<(Vec<u8>, u32)> {
        clip_with_hints(
            model,
            text,
            tuning,
            super::super::voicevox::SynthHints::default(),
            cache_hit,
        )
        .await
    }

    /// The same, for a chunk that sits in a particular place of a sentence.
    async fn clip_with_hints(
        model: &Model,
        text: &str,
        tuning: &Tuning,
        hints: super::super::voicevox::SynthHints,
        cache_hit: Option<&AtomicBool>,
    ) -> Result<(Vec<u8>, u32)> {
        let cancel = CancellationToken::new();
        let mut parts = Box::pin(samples(
            model,
            text,
            SpeechParams {
                voice: "fixture-voice",
                tuning,
                hints,
            },
            cache_hit,
            None,
            &cancel,
        ));
        let mut pcm = Vec::new();
        let mut rate = 0;
        while let Some(part) = parts.next().await {
            let (piece, source_rate) = part?;
            rate = source_rate;
            pcm.extend(piece);
        }
        Ok((pcm, rate))
    }

    /// The request bodies a speech server was asked with.
    #[derive(Default)]
    struct Recorded {
        requests: AtomicUsize,
        bodies: parking_lot::Mutex<Vec<Value>>,
    }

    async fn recorded_speech(
        State(recorded): State<Arc<Recorded>>,
        Json(request): Json<Value>,
    ) -> impl IntoResponse {
        recorded.requests.fetch_add(1, Ordering::Relaxed);
        recorded.bodies.lock().push(request);
        (
            [("content-type", "application/octet-stream")],
            vec![1_u8, 0],
        )
    }

    #[tokio::test]
    async fn a_short_phrase_is_synthesized_once_and_a_long_one_every_time() -> Result<()> {
        clear_phrase_cache();
        let recorded = Arc::new(Recorded::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(recorded_speech))
            .with_state(Arc::clone(&recorded));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let engine = model(root.path(), &format!("{endpoint}/v1"), "").await?;
        let tuning = Tuning::default();
        let first = clip(&engine, PHRASE, &tuning, None).await?;
        assert_eq!(first, (vec![1, 0], RATE));
        let hit = AtomicBool::new(false);
        let again = clip(&engine, PHRASE, &tuning, Some(&hit)).await?;
        assert_eq!(again, first);
        assert!(
            hit.load(Ordering::Relaxed),
            "the repetition came from the cache"
        );
        assert_eq!(recorded.requests.load(Ordering::Relaxed), 1);
        // A phrase too long to remember is asked for every time.
        clip(&engine, LONG_PHRASE, &tuning, None).await?;
        clip(&engine, LONG_PHRASE, &tuning, None).await?;
        assert_eq!(recorded.requests.load(Ordering::Relaxed), 3);
        clear_phrase_cache();
        Ok(())
    }

    #[tokio::test]
    async fn a_phrase_the_cache_remembers_never_waits_for_the_gate() -> Result<()> {
        clear_phrase_cache();
        let recorded = Arc::new(Recorded::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(recorded_speech))
            .with_state(Arc::clone(&recorded));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let engine = model(root.path(), &format!("{endpoint}/v1"), "").await?;
        let tuning = Tuning::default();
        let first = clip(&engine, PHRASE, &tuning, None).await?;
        // A gate that stays shut until this test opens it, as the wait for the
        // sentence the listener hears does while a later one is dispatched.
        let (shut, opened) = tokio::sync::oneshot::channel::<()>();
        let gate: super::super::voicevox::SynthGate = Box::pin(async move {
            let _opened = opened.await;
        });
        let cancel = CancellationToken::new();
        let mut parts = Box::pin(samples(
            &engine,
            PHRASE,
            SpeechParams {
                voice: "fixture-voice",
                tuning: &tuning,
                hints: super::super::voicevox::SynthHints::default(),
            },
            None,
            Some(gate),
            &cancel,
        ));
        let answered = tokio::time::timeout(Duration::from_millis(500), parts.next())
            .await
            .context("the cached phrase waited for the gate")?;
        let answered = answered.context("the cached phrase stream ended")??;
        assert_eq!(answered, first, "the cache answers the whole phrase");
        assert_eq!(
            recorded.requests.load(Ordering::Relaxed),
            1,
            "a remembered phrase costs the engine nothing"
        );
        drop(shut);
        clear_phrase_cache();
        Ok(())
    }

    #[tokio::test]
    async fn a_phrase_in_another_place_of_the_sentence_is_asked_for_again() -> Result<()> {
        clear_phrase_cache();
        let recorded = Arc::new(Recorded::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(recorded_speech))
            .with_state(Arc::clone(&recorded));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let engine = model(root.path(), &format!("{endpoint}/v1"), "").await?;
        let tuning = Tuning::default();
        let first_chunk = super::super::voicevox::SynthHints {
            first_chunk: true,
            final_chunk: false,
        };
        let first = clip_with_hints(&engine, PHRASE, &tuning, first_chunk, None).await?;
        assert_eq!(first, (vec![1, 0], RATE));
        let hit = AtomicBool::new(false);
        let again = clip_with_hints(&engine, PHRASE, &tuning, first_chunk, Some(&hit)).await?;
        assert_eq!(again, first);
        assert!(
            hit.load(Ordering::Relaxed),
            "the same place in the sentence is the same phrase"
        );
        assert_eq!(recorded.requests.load(Ordering::Relaxed), 1);
        // The hints decide the silence around the chunk, so the same words
        // elsewhere in the sentence are other samples.
        let last_chunk = super::super::voicevox::SynthHints {
            first_chunk: false,
            final_chunk: true,
        };
        let hit = AtomicBool::new(false);
        clip_with_hints(&engine, PHRASE, &tuning, last_chunk, Some(&hit)).await?;
        assert!(
            !hit.load(Ordering::Relaxed),
            "another place in the sentence is another phrase"
        );
        assert_eq!(recorded.requests.load(Ordering::Relaxed), 2);
        clear_phrase_cache();
        Ok(())
    }
}
