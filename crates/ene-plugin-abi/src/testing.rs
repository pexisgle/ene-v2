//! A [`FakeHost`]: the in-memory [`HostContext`] the plugin crates' tests drive
//! a plugin through, compiled only with the `testing` feature.
//!
//! It keeps the plugin's own KV area with each value's data class, its hybrid
//! index, the language and embedding slots and the stimuli it emits, and lets a
//! test set the host settings a plugin reads (timezone, erase generation, data
//! directory). What a test does not arrange is empty.

use crate::descriptor::DataClass;
use crate::host::{BoxFuture, HostContext, IndexDocument, IndexHit, IndexQuery, LanguageDeltaSink};
use crate::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, LanguageRequest,
    LanguageResponse,
};
use ene_domain::safety::Stimulus;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::Poll;

/// How much of a query's characters a document holds to count as a hit, so an
/// unrelated Japanese sentence does not match on two shared characters.
const MATCH_THRESHOLD: f32 = 0.5;

/// The vector space the fake's embeddings live in.
const EMBEDDING_SPACE: &str = "mock-space";

/// What a test's responder answers one language call with.
#[derive(Clone, Debug)]
pub enum Responded {
    /// This call answers with this text.
    Text(String),
    /// This call fails with this message.
    Failure(String),
    /// This call never answers, as a busy model does.
    Silence,
    /// Answer from the queue instead.
    Queued,
}

/// The closure a test answers language calls with, before the queue is read.
type Responder = dyn FnMut(&LanguageRequest) -> BoxFuture<'static, Responded> + Send;

/// What a test decides the fate of each emitted stimulus with.
type EmitOutcome = dyn Fn(&Stimulus) -> anyhow::Result<()> + Send + Sync;

/// The work a test runs while the next compare and set is in flight.
type Editing = dyn FnOnce() -> BoxFuture<'static, ()> + Send;

/// One queued language answer, in the order the test queued it.
enum Answer {
    /// The text the model answers with.
    Text(String),
    /// A call that fails with this message.
    Failure(String),
    /// A model that never answers.
    Silence,
}

/// An in-memory [`HostContext`] one test drives a plugin through.
#[derive(Default)]
pub struct FakeHost {
    key_values: Mutex<BTreeMap<String, (Value, DataClass)>>,
    documents: Mutex<BTreeMap<String, IndexDocument>>,
    answers: Mutex<VecDeque<Answer>>,
    responder: Mutex<Option<Box<Responder>>>,
    language_requests: Mutex<Vec<LanguageRequest>>,
    language_down: AtomicBool,
    embedding_requests: Mutex<Vec<EmbeddingRequest>>,
    embeddings_down: AtomicBool,
    embeddings_silent: AtomicBool,
    storage_down: AtomicBool,
    before_compare_and_set: Mutex<Option<Box<Editing>>>,
    stimuli: Mutex<Vec<Stimulus>>,
    emit_outcome: Mutex<Option<Arc<EmitOutcome>>>,
    timezone: Mutex<String>,
    erasures: AtomicU64,
    data_dir: OnceLock<PathBuf>,
}

impl std::fmt::Debug for FakeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeHost")
            .field("keys", &self.keys())
            .field("documents", &self.documents().len())
            .field("stimuli", &self.emitted().len())
            .finish_non_exhaustive()
    }
}

impl FakeHost {
    /// A host with an empty store and nothing arranged yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds one value as settings-class data, as an earlier run left it.
    pub fn seed(&self, key: &str, value: Value) {
        lock(&self.key_values).insert(key.to_owned(), (value, DataClass::Settings));
    }

    /// One stored value.
    pub fn get(&self, key: &str) -> Option<Value> {
        lock(&self.key_values)
            .get(key)
            .map(|(value, _)| value.clone())
    }

    /// Every stored key, in order.
    pub fn keys(&self) -> Vec<String> {
        lock(&self.key_values).keys().cloned().collect()
    }

    /// How many stored keys sit under `prefix`.
    pub fn count(&self, prefix: &str) -> usize {
        self.keys()
            .iter()
            .filter(|key| key.starts_with(prefix))
            .count()
    }

    /// The data class one value was written with.
    pub fn class(&self, key: &str) -> Option<DataClass> {
        lock(&self.key_values).get(key).map(|(_, class)| *class)
    }

    /// Forgets one key, as a person deleting the record does.
    pub fn remove(&self, key: &str) {
        lock(&self.key_values).remove(key);
    }

    /// Makes every later storage call fail, as a broken store does.
    pub fn break_storage(&self) {
        self.storage_down.store(true, Ordering::SeqCst);
    }

    /// Runs `edit` once, right before the next compare and set is applied.
    pub fn before_compare_and_set(
        &self,
        edit: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        *lock(&self.before_compare_and_set) = Some(Box::new(edit));
    }

    /// Queues the text the next language call answers with.
    pub fn queue_reply(&self, text: &str) {
        lock(&self.answers).push_back(Answer::Text(text.to_owned()));
    }

    /// Queues a language call that fails with `message`.
    pub fn queue_failure(&self, message: &str) {
        lock(&self.answers).push_back(Answer::Failure(message.to_owned()));
    }

    /// Queues a language call that never answers, as a hung model does.
    pub fn queue_silence(&self) {
        lock(&self.answers).push_back(Answer::Silence);
    }

    /// Answers every later language call with `responder`, before the queue.
    pub fn respond(
        &self,
        responder: impl FnMut(&LanguageRequest) -> BoxFuture<'static, Responded> + Send + 'static,
    ) {
        *lock(&self.responder) = Some(Box::new(responder));
    }

    /// Makes every later language call fail without reading the queue.
    pub fn take_language_down(&self) {
        self.language_down.store(true, Ordering::SeqCst);
    }

    /// Lets the language model answer again, as a provider that came back does.
    pub fn bring_language_up(&self) {
        self.language_down.store(false, Ordering::SeqCst);
    }

    /// Every language call the plugin made, in order.
    pub fn requests(&self) -> Vec<LanguageRequest> {
        lock(&self.language_requests).clone()
    }

    /// How many language calls the plugin made.
    pub fn model_calls(&self) -> usize {
        lock(&self.language_requests).len()
    }

    /// Every embedding call the plugin made, in order.
    pub fn embedding_requests(&self) -> Vec<EmbeddingRequest> {
        lock(&self.embedding_requests).clone()
    }

    /// Makes every later embedding call fail.
    pub fn fail_embeddings(&self) {
        self.embeddings_down.store(true, Ordering::SeqCst);
    }

    /// Makes every later embedding call hang, as a slow provider does.
    pub fn silence_embeddings(&self) {
        self.embeddings_silent.store(true, Ordering::SeqCst);
    }

    /// Writes one document into the index, as an earlier run would have.
    pub fn seed_document(&self, document: IndexDocument) {
        lock(&self.documents).insert(document.id.clone(), document);
    }

    /// Every indexed document, by id.
    pub fn documents(&self) -> BTreeMap<String, IndexDocument> {
        lock(&self.documents).clone()
    }

    /// One indexed document, when it is still stored.
    pub fn document(&self, id: &str) -> Option<IndexDocument> {
        lock(&self.documents).get(id).cloned()
    }

    /// Every stimulus emitted so far, in order.
    pub fn emitted(&self) -> Vec<Stimulus> {
        lock(&self.stimuli).clone()
    }

    /// Decides each emitted stimulus' fate until it is replaced.
    pub fn on_emit(
        &self,
        outcome: impl Fn(&Stimulus) -> anyhow::Result<()> + Send + Sync + 'static,
    ) {
        *lock(&self.emit_outcome) = Some(Arc::new(outcome));
    }

    /// Refuses every emitted stimulus with `message`, as a missing companion
    /// does.
    pub fn refuse_emit(&self, message: &str) {
        let message = message.to_owned();
        self.on_emit(move |_| Err(anyhow::anyhow!("{message}")));
    }

    /// Records every emitted stimulus again, accepting each.
    pub fn accept_emit(&self) {
        *lock(&self.emit_outcome) = None;
    }

    /// Sets the IANA timezone `host_timezone` answers; `UTC` until then.
    pub fn set_timezone(&self, timezone: &str) {
        *lock(&self.timezone) = timezone.to_owned();
    }

    /// Moves the erase generation on, as the kernel does on an erase.
    pub fn bump_erase_generation(&self) {
        self.erasures.fetch_add(1, Ordering::SeqCst);
    }

    /// Gives the plugin the data directory `data_dir` answers.
    pub fn set_data_dir(&self, dir: &Path) {
        self.data_dir.set(dir.to_path_buf()).ok();
    }

    /// The failure every storage call answers while the store is down.
    fn storage_error(&self) -> Option<anyhow::Error> {
        self.storage_down
            .load(Ordering::SeqCst)
            .then(|| anyhow::anyhow!("the fake host's store is down"))
    }
}

impl HostContext for FakeHost {
    fn storage_get(&self, key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>> {
        let error = self.storage_error();
        let value = self.get(key);
        Box::pin(async move { stored(error, value) })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let error = self.storage_error();
        if error.is_none() {
            lock(&self.key_values).insert(key.to_owned(), (value, data_class));
        }
        Box::pin(async move { stored(error, ()) })
    }

    fn storage_delete(&self, key: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        let error = self.storage_error();
        if error.is_none() {
            lock(&self.key_values).remove(key);
        }
        Box::pin(async move { stored(error, ()) })
    }

    /// Writes only when the stored value is still `expected`, under one lock,
    /// so a test sees the same atomic compare and set the host offers.
    fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>> {
        let error = self.storage_error();
        let edit = lock(&self.before_compare_and_set).take();
        let key = key.to_owned();
        Box::pin(async move {
            // The test's own write lands here, between the plugin's read and the
            // compare and set that follows it.
            if let Some(edit) = edit {
                edit().await;
            }
            if let Some(error) = error {
                return Err(error);
            }
            let mut key_values = lock(&self.key_values);
            if key_values.get(&key).map(|(value, _)| value.clone()) != expected {
                return Ok(false);
            }
            match new {
                Some(value) => drop(key_values.insert(key, (value, data_class))),
                None => drop(key_values.remove(&key)),
            }
            Ok(true)
        })
    }

    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
        let error = self.storage_error();
        let prefix = prefix.map(str::to_owned);
        let keys: Vec<String> = self
            .keys()
            .into_iter()
            .filter(|key| {
                prefix
                    .as_deref()
                    .is_none_or(|prefix| key.starts_with(prefix))
            })
            .collect();
        Box::pin(async move { stored(error, keys) })
    }

    fn model_language(
        &self,
        request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        lock(&self.language_requests).push(request.clone());
        let respond = lock(&self.responder)
            .as_mut()
            .map(|respond| respond(&request));
        let down = self.language_down.load(Ordering::SeqCst);
        Box::pin(async move {
            // An awaited call: let the test's other tasks run while this "model"
            // is in flight.
            yield_once().await;
            if let Some(respond) = respond {
                match respond.await {
                    Responded::Text(text) => return Ok(answered(text)),
                    Responded::Failure(message) => return Err(anyhow::anyhow!(message)),
                    Responded::Silence => return std::future::pending().await,
                    Responded::Queued => {}
                }
            }
            if down {
                return Err(anyhow::anyhow!("the mock model is down"));
            }
            let queued = lock(&self.answers).pop_front();
            match queued {
                Some(Answer::Text(text)) => Ok(answered(text)),
                Some(Answer::Failure(message)) => Err(anyhow::anyhow!(message)),
                Some(Answer::Silence) => std::future::pending().await,
                None => Err(anyhow::anyhow!(
                    "the fake language model has no answer queued"
                )),
            }
        })
    }

    fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
        lock(&self.embedding_requests).push(request.clone());
        if self.embeddings_silent.load(Ordering::SeqCst) {
            return Box::pin(std::future::pending());
        }
        let answer = if self.embeddings_down.load(Ordering::SeqCst) {
            Err(anyhow::anyhow!("the fake embedding model is down"))
        } else {
            Ok(EmbeddingResponse {
                // A deterministic vector, so two embeddings of one text match.
                vectors: request
                    .input
                    .iter()
                    .map(|text| vec![text.chars().count() as f32, 1.0])
                    .collect(),
                space_id: EMBEDDING_SPACE.to_owned(),
                usage: None,
            })
        };
        Box::pin(async move { answer })
    }

    fn emit_stimulus(&self, stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>> {
        let outcome = lock(&self.emit_outcome).clone();
        let accepted = match &outcome {
            Some(outcome) => outcome(&stimulus),
            None => Ok(()),
        };
        Box::pin(async move {
            accepted?;
            lock(&self.stimuli).push(stimulus);
            Ok(())
        })
    }

    fn index_put(&self, document: IndexDocument) -> BoxFuture<'_, anyhow::Result<()>> {
        self.seed_document(document);
        Box::pin(async { Ok(()) })
    }

    fn index_get(&self, id: &str) -> BoxFuture<'_, anyhow::Result<Option<IndexDocument>>> {
        let document = self.document(id);
        Box::pin(async move { Ok(document) })
    }

    fn index_delete(&self, id: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        lock(&self.documents).remove(id);
        Box::pin(async { Ok(()) })
    }

    fn index_search(&self, query: IndexQuery) -> BoxFuture<'_, anyhow::Result<Vec<IndexHit>>> {
        let text = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let mut hits: Vec<IndexHit> = lock(&self.documents)
            .values()
            .filter(|document| visible_to(document, &query))
            .filter_map(|document| {
                let score = match text {
                    Some(text) => score(&document.text, text)?,
                    None => 1.0,
                };
                Some(IndexHit {
                    id: document.id.clone(),
                    companion_id: document.companion_id.clone(),
                    text: document.text.clone(),
                    metadata: document.metadata.clone(),
                    score,
                })
            })
            .collect();
        hits.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.id.cmp(&right.id))
        });
        // A plain listing honours the offset, as the host's own index does.
        let start = if text.is_none() {
            query.offset as usize
        } else {
            0
        };
        let hits: Vec<IndexHit> = hits
            .into_iter()
            .skip(start)
            .take(query.limit.max(1))
            .collect();
        Box::pin(async move { Ok(hits) })
    }

    fn host_timezone(&self) -> BoxFuture<'_, anyhow::Result<String>> {
        let timezone = lock(&self.timezone).clone();
        let timezone = if timezone.is_empty() {
            "UTC".to_owned()
        } else {
            timezone
        };
        Box::pin(async move { Ok(timezone) })
    }

    fn erase_generation(&self) -> u64 {
        self.erasures.load(Ordering::SeqCst)
    }

    fn data_dir(&self) -> Option<&Path> {
        self.data_dir.get().map(PathBuf::as_path)
    }
}

/// The value one lock holds, even when a panic poisoned it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The answer of one storage call, once the store has answered or failed.
fn stored<T>(error: Option<anyhow::Error>, value: T) -> anyhow::Result<T> {
    match error {
        Some(error) => Err(error),
        None => Ok(value),
    }
}

/// One language answer carrying `text`.
fn answered(text: String) -> LanguageResponse {
    LanguageResponse {
        message: AssistantMessage::new(vec![AssistantContent::text(text)]),
        usage: None,
        finish_reason: None,
    }
}

/// Yields once to the executor, so an awaited model call lets other work run.
async fn yield_once() {
    let mut yielded = false;
    std::future::poll_fn(move |context| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        context.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Whether one document answers the query's companion filter.
fn visible_to(document: &IndexDocument, query: &IndexQuery) -> bool {
    match &query.companion_id {
        None => true,
        Some(companion) => {
            document.companion_id.as_ref() == Some(companion)
                || (query.include_shared && document.companion_id.is_none())
        }
    }
}

/// How well one document's text answers a query, when well enough to count.
fn score(text: &str, query: &str) -> Option<f32> {
    let characters: Vec<char> = query.chars().filter(|c| !c.is_whitespace()).collect();
    if characters.is_empty() {
        return None;
    }
    let matched = characters.iter().filter(|c| text.contains(**c)).count();
    let ratio = matched as f32 / characters.len() as f32;
    (ratio >= MATCH_THRESHOLD).then_some(ratio * 0.9)
}
