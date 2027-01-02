//! A [`FakeHost`]: the in-process [`HostService`] the plugin crates' tests drive
//! a plugin through, compiled only with the `testing` feature.
//!
//! It keeps the plugin's own KV area with each value's data class, its hybrid
//! index, the language and embedding slots and the stimuli it emits, and lets a
//! test set the host settings a plugin reads (timezone, erase generation, data
//! directory). What a test does not arrange is empty.
//!
//! [`FakeHost::context`] hands a plugin the same [`HostContext`] the real host
//! does, served over remoc's local use: the calls a plugin makes reach these
//! methods with no connection and no encoding in between, so a test observes
//! exactly what the plugin asked for.

use crate::descriptor::DataClass;
use crate::host::{
    BoxFuture, HostContext, HostService, HostServiceServerShared, IndexDocument, IndexHit,
    IndexQuery,
};
use crate::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, LanguageRequest,
    LanguageResponse,
};
use crate::rpc::{DeltaSender, GenerationSender, RpcError, WireCodec, generation_channel};
use ene_domain::safety::Stimulus;
use remoc::rtc::ServerShared;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// An in-memory [`HostService`] one test drives a plugin through.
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
    erasures: GenerationSender,
    data_dir: OnceLock<PathBuf>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            key_values: Mutex::default(),
            documents: Mutex::default(),
            answers: Mutex::default(),
            responder: Mutex::default(),
            language_requests: Mutex::default(),
            language_down: AtomicBool::default(),
            embedding_requests: Mutex::default(),
            embeddings_down: AtomicBool::default(),
            embeddings_silent: AtomicBool::default(),
            storage_down: AtomicBool::default(),
            before_compare_and_set: Mutex::default(),
            stimuli: Mutex::default(),
            emit_outcome: Mutex::default(),
            timezone: Mutex::default(),
            erasures: generation_channel(0).0,
            data_dir: OnceLock::default(),
        }
    }
}

impl std::fmt::Debug for FakeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeHost")
            .field("keys", &self.keys())
            .field("documents", &self.documents().len())
            .field("stimuli", &self.emitted().len())
            .field("erase_generation", &self.erase_generation())
            .finish_non_exhaustive()
    }
}

impl FakeHost {
    /// A host with an empty store and nothing arranged yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The [`HostContext`] a plugin gets from this host, served in this process.
    ///
    /// This is remoc's local use: the client a plugin receives and these methods
    /// meet with no connection between them, and the server ends by itself once
    /// every context clone is dropped.
    pub fn context(self: &Arc<Self>) -> HostContext {
        let (server, service) = HostServiceServerShared::<Self, WireCodec>::new(Arc::clone(self));
        drop(tokio::spawn(async move {
            if let Err(error) = server.serve().await {
                tracing::debug!(%error, "the fake host rpc server stopped");
            }
        }));
        HostContext::new(
            service,
            self.data_dir.get().cloned(),
            self.erasures.subscribe(),
        )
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
    ///
    /// The push is immediate: the watch channel carries no rate limit, so a
    /// plugin's next read of [`HostContext::erase_generation`] sees it, however
    /// deep in its own work it is.
    pub fn bump_erase_generation(&self) {
        self.erasures
            .send_modify(|generation| *generation = generation.saturating_add(1));
    }

    /// The erase generation this host is on.
    pub fn erase_generation(&self) -> u64 {
        *self.erasures.borrow()
    }

    /// Gives the plugin the data directory `data_dir` answers.
    pub fn set_data_dir(&self, dir: &Path) {
        self.data_dir.set(dir.to_path_buf()).ok();
    }

    /// The failure every storage call answers while the store is down.
    fn storage_error(&self) -> Option<RpcError> {
        self.storage_down
            .load(Ordering::SeqCst)
            .then(|| RpcError::Remote("the fake host's store is down".to_owned()))
    }

    /// The answer of one language call, streamed as one delta when the caller
    /// asked for deltas.
    async fn answered(&self, text: String, delta_tx: Option<DeltaSender>) -> LanguageResponse {
        if let Some(delta_tx) = delta_tx {
            drop(delta_tx.send(text.clone()).await);
        }
        answered(text)
    }
}

impl HostService for FakeHost {
    async fn storage_get(&self, key: String) -> Result<Option<Value>, RpcError> {
        match self.storage_error() {
            Some(error) => Err(error),
            None => Ok(self.get(&key)),
        }
    }

    async fn storage_set(
        &self,
        key: String,
        value: Value,
        data_class: DataClass,
    ) -> Result<(), RpcError> {
        if let Some(error) = self.storage_error() {
            return Err(error);
        }
        lock(&self.key_values).insert(key, (value, data_class));
        Ok(())
    }

    async fn storage_delete(&self, key: String) -> Result<(), RpcError> {
        if let Some(error) = self.storage_error() {
            return Err(error);
        }
        lock(&self.key_values).remove(&key);
        Ok(())
    }

    /// Writes only when the stored value is still `expected`, under one lock,
    /// so a test sees the same atomic compare and set the host offers.
    async fn storage_compare_and_set(
        &self,
        key: String,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> Result<bool, RpcError> {
        let error = self.storage_error();
        let edit = lock(&self.before_compare_and_set).take();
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
    }

    async fn storage_list(&self, prefix: Option<String>) -> Result<Vec<String>, RpcError> {
        if let Some(error) = self.storage_error() {
            return Err(error);
        }
        Ok(self
            .keys()
            .into_iter()
            .filter(|key| {
                prefix
                    .as_deref()
                    .is_none_or(|prefix| key.starts_with(prefix))
            })
            .collect())
    }

    async fn model_language(
        &self,
        request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, RpcError> {
        lock(&self.language_requests).push(request.clone());
        let respond = lock(&self.responder)
            .as_mut()
            .map(|respond| respond(&request));
        let down = self.language_down.load(Ordering::SeqCst);
        // An awaited call: let the test's other tasks run while this "model" is
        // in flight.
        yield_once().await;
        if let Some(respond) = respond {
            let text = match respond.await {
                Responded::Text(text) => Some(text),
                Responded::Failure(message) => return Err(RpcError::Remote(message)),
                Responded::Silence => std::future::pending().await,
                Responded::Queued => None,
            };
            if let Some(text) = text {
                return Ok(self.answered(text, delta_tx).await);
            }
        }
        if down {
            return Err(RpcError::Remote("the mock model is down".to_owned()));
        }
        // Read under the lock, then let it go: the answer may wait forever.
        let queued = lock(&self.answers).pop_front();
        let text = match queued {
            Some(Answer::Text(text)) => text,
            Some(Answer::Failure(message)) => return Err(RpcError::Remote(message)),
            Some(Answer::Silence) => std::future::pending().await,
            None => {
                return Err(RpcError::Remote(
                    "the fake language model has no answer queued".to_owned(),
                ));
            }
        };
        Ok(self.answered(text, delta_tx).await)
    }

    async fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> Result<EmbeddingResponse, RpcError> {
        lock(&self.embedding_requests).push(request.clone());
        if self.embeddings_silent.load(Ordering::SeqCst) {
            return std::future::pending().await;
        }
        if self.embeddings_down.load(Ordering::SeqCst) {
            return Err(RpcError::Remote(
                "the fake embedding model is down".to_owned(),
            ));
        }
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
    }

    async fn emit_stimulus(&self, stimulus: Stimulus) -> Result<(), RpcError> {
        let outcome = lock(&self.emit_outcome).clone();
        if let Some(outcome) = &outcome {
            outcome(&stimulus).map_err(RpcError::from)?;
        }
        lock(&self.stimuli).push(stimulus);
        Ok(())
    }

    async fn index_put(&self, document: IndexDocument) -> Result<(), RpcError> {
        self.seed_document(document);
        Ok(())
    }

    async fn index_get(&self, id: String) -> Result<Option<IndexDocument>, RpcError> {
        Ok(self.document(&id))
    }

    async fn index_delete(&self, id: String) -> Result<(), RpcError> {
        lock(&self.documents).remove(&id);
        Ok(())
    }

    async fn index_search(&self, query: IndexQuery) -> Result<Vec<IndexHit>, RpcError> {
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
        Ok(hits
            .into_iter()
            .skip(start)
            .take(query.limit.max(1))
            .collect())
    }

    async fn host_timezone(&self) -> Result<String, RpcError> {
        let timezone = lock(&self.timezone).clone();
        Ok(if timezone.is_empty() {
            "UTC".to_owned()
        } else {
            timezone
        })
    }
}

/// The value one lock holds, even when a panic poisoned it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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
