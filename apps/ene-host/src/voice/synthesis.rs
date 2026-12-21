//! Synthesis: one call per sentence, normalized to the wire rate.
//!
//! An OpenAI-compatible engine answers as it synthesizes, so a sentence starts
//! playing before the engine has finished it. A short spoken phrase - an
//! acknowledgement, a greeting - is answered from a process-local cache
//! instead, which costs no round-trip at all.

use super::Tuning;
use crate::model::{Adapter, Model};
use anyhow::{Context as _, Result, ensure};
use futures_util::{Stream, StreamExt};
use parking_lot::Mutex;
use rig_core::audio_generation::AudioGenerationRequestBuilder;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

/// The boxed PCM stream an engine answers one sentence with.
type SampleStream<'a> = std::pin::Pin<Box<dyn Stream<Item = Result<(Vec<u8>, u32)>> + Send + 'a>>;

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
    // A VOICEVOX engine answers one sentence in a single piece already, so its
    // own buffered call is the whole sentence this asks for.
    if let Adapter::Voicevox = model.adapter {
        return tokio::select! {
            () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
            clip = super::voicevox::synthesize(model, text, &voice, tuning) => clip,
        };
    }
    let stream = samples(
        model,
        text,
        SpeechParams {
            voice: &voice,
            tuning,
            hints: super::voicevox::SynthHints::default(),
            cache_hit: None,
        },
        None,
        cancel,
    );
    tokio::pin!(stream);
    let mut clip = Vec::new();
    let mut rate = 0;
    while let Some(part) = stream.next().await {
        let (pcm, source_rate) = part?;
        rate = source_rate;
        ensure!(
            clip.len() + pcm.len() <= MAX_AUDIO,
            "speech exceeds audio budget"
        );
        clip.extend(pcm);
    }
    ensure!(rate != 0, "provider returned no audio");
    Ok((clip, rate))
}

/// The engine-bound parameters one sentence is synthesized with.
///
/// `hints` tells an engine which pieces of a longer utterance this sentence is,
/// and `cache_hit` is raised when the audio came from the phrase cache instead
/// of the engine.
#[derive(Clone, Copy)]
pub(super) struct SpeechParams<'a> {
    pub(super) voice: &'a str,
    pub(super) tuning: &'a Tuning,
    pub(super) hints: super::voicevox::SynthHints,
    pub(super) cache_hit: Option<&'a AtomicBool>,
}

/// PCM yielded by the provider before the rest of this sentence has been synthesized.
///
/// `gate` is the wait a caller holds the sentence's synthesis behind: everything
/// an engine prepares before it synthesizes - a VOICEVOX audio query, the
/// request itself - runs at once, and only the synthesis waits. An engine that
/// answers from the phrase cache waits for nothing at all.
pub(super) fn samples<'a>(
    model: &'a Model,
    text: &'a str,
    params: SpeechParams<'a>,
    gate: Option<super::voicevox::SynthGate>,
    cancel: &'a CancellationToken,
) -> impl Stream<Item = Result<(Vec<u8>, u32)>> + 'a {
    let SpeechParams {
        voice,
        tuning,
        hints,
        cache_hit,
    } = params;
    async_stream::try_stream! {
        let mut gate = gate;
        let key = phrase_key(model, text, voice, tuning, hints);
        let remembered = match &key {
            Some(key) => cached_phrase(key),
            None => None,
        };
        if let Some((pcm, rate)) = remembered {
            if let Some(flag) = cache_hit {
                flag.store(true, Ordering::Relaxed);
            }
            yield (pcm, rate);
        } else if let Adapter::Plugin(plugin) = &model.adapter {
            // A plugin answers a sentence in full, with nothing to stream.
            await_gate(gate.take(), cancel).await?;
            let clip = tokio::select! {
                () = cancel.cancelled() => None,
                clip = plugin.synthesize(&model.selection.model, voice, text, tuning, cancel) => Some(clip),
            };
            match clip {
                Some(clip) => yield clip?,
                None => Err(crate::error::denied("speech cancelled"))?,
            }
        } else if model.gemini().is_some() {
            await_gate(gate.take(), cancel).await?;
            let clip = tokio::select! {
                () = cancel.cancelled() => None,
                clip = gemini_speech(model, text, voice, cancel) => Some(clip),
            };
            match clip {
                Some(clip) => yield clip?,
                None => Err(crate::error::denied("speech cancelled"))?,
            }
        } else {
            // VOICEVOX and an OpenAI-compatible server answer in pieces.
            let mut parts: SampleStream<'a> = if let Adapter::Voicevox = model.adapter {
                // The engine holds its own request behind the gate, so its
                // audio query runs while the previous sentence still plays.
                Box::pin(super::voicevox::synthesize_stream_gated(
                    model,
                    text,
                    voice,
                    tuning,
                    hints,
                    gate.take(),
                    cancel,
                ))
            } else {
                await_gate(gate.take(), cancel).await?;
                Box::pin(openai_speech_stream(model, text, voice, tuning, cancel))
            };
            let mut collector = Collector::new(key);
            let mut rate = 0;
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
                rate = source_rate;
                collector.push(&pcm);
                yield (pcm, source_rate);
            }
            collector.remember(rate);
        }
    }
}

pub(crate) const MAX_AUDIO: usize = 12 * 1024 * 1024;

/// Waits for the caller's gate to open, unless the turn is cancelled first.
///
/// The gate is what a sentence's synthesis waits behind while the sentence the
/// listener hears is still playing; an engine that has nothing to prepare waits
/// for it right before its own request.
async fn await_gate(
    gate: Option<super::voicevox::SynthGate>,
    cancel: &CancellationToken,
) -> Result<()> {
    let Some(gate) = gate else {
        return Ok(());
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
        () = gate => Ok(()),
    }
}

/// Gemini's buffered speech, decoded off the async runtime.
async fn gemini_speech(
    model: &Model,
    text: &str,
    voice: &str,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, u32)> {
    let Some(provider) = model.gemini() else {
        return Err(crate::error::invalid("role requires a Gemini provider"));
    };
    let voice = if voice.trim().is_empty() {
        "Kore"
    } else {
        voice.trim()
    };
    let request = AudioGenerationRequestBuilder::new(text, voice).build();
    let generation = provider
        .audio_generation(&model.selection.model)
        .call(request);
    let response = tokio::select! {
        () = cancel.cancelled() => return Err(crate::error::denied("speech cancelled")),
        result = generation => result.map_err(crate::model::provider_error)?,
    };
    decode_wav_async(response.audio).await
}

/// Decodes engine WAV audio off the async runtime; a long clip would otherwise
/// stall every other speech and transcription task on the worker.
async fn decode_wav_async(data: Vec<u8>) -> Result<(Vec<u8>, u32)> {
    tokio::task::spawn_blocking(move || super::wav::decode_wav(&data))
        .await
        .context("audio decoding task failed")?
}

/// OpenAI-compatible speech, streamed as the server produces it.
///
/// A server that answers a WAV is read past its header and streamed as the
/// samples that follow it; a server that answers raw PCM is streamed as it is.
fn openai_speech_stream<'a>(
    model: &'a Model,
    text: &'a str,
    voice: &'a str,
    tuning: &'a Tuning,
    cancel: &'a CancellationToken,
) -> impl Stream<Item = Result<(Vec<u8>, u32)>> + 'a {
    async_stream::try_stream! {
        let request = speech_request(model, text, voice, tuning)?;
        let response = speech_response(model, request, cancel).await?;
        let mut body = response.into_body();
        let mut buffer: Vec<u8> = Vec::new();
        let mut rate = None;
        let mut total = 0;
        while let Some(chunk) = next_chunk(&mut body, cancel).await? {
            buffer.extend_from_slice(&chunk);
            if rate.is_none() {
                match framing(&buffer)? {
                    // The first bytes are still arriving.
                    Framing::Undecided => continue,
                    Framing::Pcm => rate = Some(super::WIRE_RATE),
                    Framing::Wav(header) => {
                        buffer.drain(..header.data_offset);
                        rate = Some(header.sample_rate);
                    }
                }
            }
            let Some(sample_rate) = rate else { continue };
            // A trailing odd byte stays behind for the chunk it belongs to, so
            // a 16-bit sample is never split across two pieces.
            let pcm = take_aligned(&mut buffer);
            if pcm.is_empty() {
                continue;
            }
            total += pcm.len();
            // The stream macro cannot rewrite a check inside a nested macro,
            // so the budget is a plain comparison here.
            if total > MAX_AUDIO {
                Err(anyhow::anyhow!("speech exceeds audio budget"))?;
            }
            yield (pcm, sample_rate);
        }
        // An answer shorter than the tag that decides its framing is PCM too.
        if rate.is_none() && !buffer.starts_with(b"RIFF") {
            rate = Some(super::WIRE_RATE);
        }
        if let Some(sample_rate) = rate {
            let pcm = take_aligned(&mut buffer);
            if !pcm.is_empty() {
                total += pcm.len();
                if total > MAX_AUDIO {
                    Err(anyhow::anyhow!("speech exceeds audio budget"))?;
                }
                yield (pcm, sample_rate);
            }
        }
        if !buffer.is_empty() {
            Err(anyhow::anyhow!(
                "the speech server's audio ended inside a sample"
            ))?;
        }
        if rate.is_none() {
            Err(anyhow::anyhow!("the speech server returned no audio"))?;
        }
    }
}

/// The fields a connection's `extra_body` may not replace.
const RESERVED: [&str; 4] = ["model", "input", "voice", "response_format"];

/// The `/audio/speech` request one sentence becomes.
fn speech_request(
    model: &Model,
    text: &str,
    voice: &str,
    tuning: &Tuning,
) -> Result<http::Request<bytes::Bytes>> {
    let voice = if voice.trim().is_empty() {
        "alloy"
    } else {
        voice.trim()
    };
    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(model.selection.model));
    body.insert("input".into(), json!(text));
    body.insert("voice".into(), json!(voice));
    body.insert("response_format".into(), json!("pcm"));
    body.insert("speed".into(), json!(tuning.speed));
    if !tuning.style.is_empty() {
        // The engines that accept a prose style read it as delivery instructions.
        body.insert("instructions".into(), json!(tuning.style));
    }
    let options = super::options::Options::parse(&model.connection)?;
    // An engine's own switches, such as Irodori-TTS's `num_steps`, ride along
    // as they are, unless they would redefine the request.
    for (key, value) in options.extra_body.unwrap_or_default() {
        if RESERVED.contains(&key.as_str()) {
            continue;
        }
        body.insert(key, value);
    }
    if let Some(mut irodori) = options.irodori {
        // Irodori-TTS reads the character's style as the voice design caption.
        if !tuning.style.is_empty()
            && let Some(fields) = irodori.as_object_mut()
            && !fields.contains_key("caption")
        {
            fields.insert("caption".into(), json!(tuning.style));
        }
        body.insert("irodori".into(), irodori);
    }
    let url = format!("{}/audio/speech", model.endpoint.trim_end_matches('/'));
    let body = serde_json::to_vec(&serde_json::Value::Object(body))?;
    Ok(http::Request::post(url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(bytes::Bytes::from(body))?)
}

/// Posts the request and holds the answer's own body, which streams.
async fn speech_response(
    model: &Model,
    request: http::Request<bytes::Bytes>,
    cancel: &CancellationToken,
) -> Result<rig_core::http_client::StreamingResponse> {
    use rig_core::http_client::HttpClientExt as _;
    let answer = tokio::select! {
        () = cancel.cancelled() => Err(crate::error::denied("speech cancelled"))?,
        answer = model.http.send_streaming(request) => answer,
    };
    // The transport's own message can quote the request, which carries the
    // character's words, so only the failure itself reaches the log.
    let response = answer.map_err(|_| anyhow::anyhow!("the speech server is unreachable"))?;
    let status = response.status();
    ensure!(
        status.is_success(),
        "the speech server refused the request: {status}"
    );
    Ok(response)
}

/// Waits for the next piece of the answer, unless the turn is cancelled first.
async fn next_chunk(
    chunks: &mut rig_core::http_client::BoxedStream,
    cancel: &CancellationToken,
) -> Result<Option<bytes::Bytes>> {
    tokio::select! {
        () = cancel.cancelled() => Err(crate::error::denied("speech cancelled")),
        chunk = chunks.next() => match chunk {
            Some(chunk) => Ok(Some(chunk.map_err(|_| {
                anyhow::anyhow!("the speech server's audio stopped early")
            })?)),
            None => Ok(None),
        },
    }
}

/// How the first bytes of a streamed answer are framed.
enum Framing {
    /// Not enough bytes have arrived to tell yet.
    Undecided,
    /// Raw 16-bit PCM at the wire rate.
    Pcm,
    /// A WAV, with the header the caller skips.
    Wav(super::wav::WavHeader),
}

/// Reads the framing of `buffer`, which only ever grows.
fn framing(buffer: &[u8]) -> Result<Framing> {
    // The shortest tag that decides between a WAV and raw samples.
    const TAG: usize = 4;
    if buffer.len() < TAG {
        return Ok(if b"RIFF".starts_with(buffer) {
            Framing::Undecided
        } else {
            Framing::Pcm
        });
    }
    if !buffer.starts_with(b"RIFF") {
        return Ok(Framing::Pcm);
    }
    Ok(match super::wav::parse_wav_header(buffer)? {
        Some(header) => Framing::Wav(header),
        None => Framing::Undecided,
    })
}

/// Takes the whole samples out of `buffer`, leaving a trailing odd byte for the
/// chunk it belongs to.
fn take_aligned(buffer: &mut Vec<u8>) -> Vec<u8> {
    let aligned = buffer.len() & !1;
    let tail = buffer.split_off(aligned);
    std::mem::replace(buffer, tail)
}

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
    pitch_bits: u32,
    style: String,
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

    /// Forgets every remembered phrase.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "the tests clear the phrase cache")
    )]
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
fn phrase_key(
    model: &Model,
    text: &str,
    voice: &str,
    tuning: &Tuning,
    hints: super::voicevox::SynthHints,
) -> Option<PhraseKey> {
    let text = text.trim();
    if text.chars().count() > SHORT_PHRASE_CHARS {
        return None;
    }
    Some(PhraseKey {
        endpoint: model.endpoint.clone(),
        model: model.selection.model.clone(),
        voice: voice.trim().to_owned(),
        speed_bits: tuning.speed.to_bits(),
        pitch_bits: tuning.pitch.to_bits(),
        style: tuning.style.clone(),
        first_chunk: hints.first_chunk,
        final_chunk: hints.final_chunk,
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
    use axum::{Json, Router, body::Body, extract::State, response::IntoResponse, routing::post};
    use bytes::Bytes;
    use serde_json::{Value, json};
    use std::{
        sync::{Arc, atomic::AtomicUsize},
        time::Duration,
    };
    use tokio::sync::Notify;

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
            pitch_bits: 0.0_f32.to_bits(),
            style: String::new(),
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

    #[test]
    fn a_framing_waits_for_the_bytes_that_decide_it() {
        let wav = super::super::wav::encode_wav(16_000, &[1, 0, 2, 0]).unwrap();
        assert!(matches!(
            framing(b"RIF").unwrap_or(Framing::Pcm),
            Framing::Undecided
        ));
        assert!(matches!(
            framing(&wav[..20]).unwrap_or(Framing::Pcm),
            Framing::Undecided
        ));
        assert!(matches!(
            framing(&wav).unwrap_or(Framing::Pcm),
            Framing::Wav(super::super::wav::WavHeader {
                sample_rate: 16_000,
                data_offset: 44
            })
        ));
        // Anything else is raw PCM at the wire rate.
        assert!(matches!(
            framing(&[1, 0, 2, 0]).unwrap_or(Framing::Pcm),
            Framing::Pcm
        ));
    }

    #[test]
    fn an_odd_trailing_byte_waits_for_the_rest_of_its_sample() {
        let mut buffer = vec![1, 0, 2];
        assert_eq!(take_aligned(&mut buffer), vec![1, 0]);
        assert_eq!(buffer, vec![2]);
        buffer.push(0);
        assert_eq!(take_aligned(&mut buffer), vec![2, 0]);
        assert_eq!(buffer, [] as [u8; 0]);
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
    async fn model(state: &std::path::Path, endpoint: &str, options: &str) -> Result<Model> {
        let db = crate::store::open(state).await?;
        let models = crate::model::Models::new(db, state.to_owned())?;
        let connection = ene_rpc::Connection {
            id: "fixture".into(),
            name: "fixture".into(),
            endpoint: endpoint.into(),
            adapter: "openai-compatible".into(),
            enabled: true,
            kind: ene_rpc::ProviderKind::Model.into(),
            options_json: options.into(),
            ..Default::default()
        };
        let selection = ene_rpc::ModelSelection {
            role: ene_rpc::model_selection::Role::Synthesis.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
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
                cache_hit,
            },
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

    /// A speech server that only sends its last piece once the first arrived.
    #[derive(Default)]
    struct Gate {
        released: Notify,
        hits: AtomicUsize,
        sent: AtomicUsize,
    }

    async fn gated_speech(State(gate): State<Arc<Gate>>) -> impl IntoResponse {
        gate.hits.fetch_add(1, Ordering::Relaxed);
        let first = gate.clone();
        let stream = async_stream::stream! {
            first.sent.fetch_add(1, Ordering::Relaxed);
            yield Ok::<_, std::io::Error>(Bytes::from_static(&[1, 0, 2]));
            gate.released.notified().await;
            first.sent.fetch_add(1, Ordering::Relaxed);
            yield Ok(Bytes::from_static(&[0, 3, 0]));
        };
        Body::from_stream(stream)
    }

    #[tokio::test]
    async fn a_streamed_answer_arrives_before_the_server_has_finished_it() -> Result<()> {
        let gate = Arc::new(Gate::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(gated_speech))
            .with_state(Arc::clone(&gate));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let engine = model(root.path(), &format!("{endpoint}/v1"), "").await?;
        let cancel = CancellationToken::new();
        let hints = super::super::voicevox::SynthHints::default();
        let tuning = Tuning::default();
        let mut parts = Box::pin(samples(
            &engine,
            "The speaker fixture is long enough",
            SpeechParams {
                voice: "fixture-voice",
                tuning: &tuning,
                hints,
                cache_hit: None,
            },
            None,
            &cancel,
        ));
        // The first piece is what the server had already sent: two samples,
        // while the odd byte of the third waits for the rest of its sample.
        let first = tokio::time::timeout(Duration::from_millis(800), parts.next())
            .await?
            .context("the stream ended early")??;
        assert_eq!(first, (vec![1, 0], RATE));
        // The fixture sends the rest only because that first piece arrived.
        gate.released.notify_one();
        let second = tokio::time::timeout(Duration::from_secs(5), parts.next())
            .await?
            .context("the stream ended early")??;
        assert_eq!(second, (vec![2, 0, 3, 0], RATE));
        let rest = tokio::time::timeout(Duration::from_secs(5), parts.next())
            .await
            .context("the stream did not end")?;
        assert!(rest.is_none(), "{rest:?}");
        Ok(())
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
    async fn an_engines_own_switches_ride_along_without_redefining_the_request() -> Result<()> {
        let recorded = Arc::new(Recorded::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(recorded_speech))
            .with_state(Arc::clone(&recorded));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let options = json!({
            "extra_body": {
                "num_steps": 10,
                "cfg_scale": 1.5,
                "model": "wrong",
                "input": "wrong",
                "voice": "wrong",
                "response_format": "wav",
            },
            "irodori": {"mode": "fast"},
        });
        let engine = model(root.path(), &format!("{endpoint}/v1"), &options.to_string()).await?;
        let tuning = Tuning {
            speed: 1.25,
            pitch: 0.0,
            style: "gentle".into(),
        };
        let answer = clip(&engine, "The style fixture is long enough", &tuning, None).await?;
        assert_eq!(answer, (vec![1, 0], RATE));
        let body = recorded.bodies.lock().remove(0);
        // The reserved fields are the request's own.
        assert_eq!(body["model"], "fixture");
        assert_eq!(body["input"], "The style fixture is long enough");
        assert_eq!(body["voice"], "fixture-voice");
        assert_eq!(body["response_format"], "pcm");
        assert_eq!(body["speed"], 1.25);
        // A style is both the delivery instructions and the voice design.
        assert_eq!(body["instructions"], "gentle");
        assert_eq!(body["irodori"]["mode"], "fast");
        assert_eq!(body["irodori"]["caption"], "gentle");
        // An engine's own switches ride along as they are.
        assert_eq!(body["num_steps"], 10);
        assert_eq!(body["cfg_scale"], 1.5);
        Ok(())
    }

    #[tokio::test]
    async fn a_caption_the_connection_names_is_not_replaced_by_the_style() -> Result<()> {
        let recorded = Arc::new(Recorded::default());
        let router = Router::new()
            .route("/v1/audio/speech", post(recorded_speech))
            .with_state(Arc::clone(&recorded));
        let (endpoint, _served) = serve(router).await?;
        let root = tempfile::tempdir()?;
        let options = json!({"irodori": {"mode": "fast", "caption": "preset"}});
        let engine = model(root.path(), &format!("{endpoint}/v1"), &options.to_string()).await?;
        let tuning = Tuning {
            speed: 1.0,
            pitch: 0.0,
            style: "gentle".into(),
        };
        clip(&engine, "The caption fixture is long enough", &tuning, None).await?;
        let body = recorded.bodies.lock().remove(0);
        assert_eq!(body["irodori"]["caption"], "preset");
        // A character without a style asks for no instructions at all.
        let plain = Tuning::default();
        clip(&engine, "The plain fixture is long enough", &plain, None).await?;
        let body = recorded.bodies.lock().remove(0);
        assert!(body.get("instructions").is_none(), "{body}");
        Ok(())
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
                cache_hit: None,
            },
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
