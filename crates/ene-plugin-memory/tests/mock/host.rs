#![forbid(unsafe_code)]
// Every test binary drives a different part of this host, so the parts it does
// not need are unused in that binary alone.
#![allow(dead_code)]

//! An in-memory `HostContext` for the behaviour tests: the plugin's namespaced
//! KV, its hybrid index, the model slots and a temporary data directory, all
//! observable from the test.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::Result;
use ene_domain::id::BlobId;
use ene_domain::id::{CompanionId, MessageId, WorkSessionId};
use ene_domain::safety::Stimulus;
use ene_domain::types::SpeakerKind;
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{
    BeforeTurnInput, CompactMessage, EraseScope, OnCompactInput, OnCompanionDeletedInput,
    OnHistoryErasedInput, PromptContribution, ToolCallOutput,
};
use ene_plugin_abi::host::{
    BlobData, BoxFuture, Extension, HistorySearchHit, HostContext, HostPlugin, IndexDocument,
    IndexHit, IndexQuery, LanguageDeltaSink, PluginToolCall,
};
use ene_plugin_abi::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, LanguageRequest,
    LanguageResponse,
};
use ene_plugin_memory::MemoryPlugin;
use parking_lot::Mutex;
use serde_json::{Map, Value};

/// How much of the query's characters a document must hold to count as a hit,
/// so an unrelated Japanese sentence does not match on two shared characters.
const MATCH_THRESHOLD: f32 = 0.5;

/// The in-memory host one test drives the plugin through.
pub(crate) struct MockHost {
    dir: PathBuf,
    kv: Mutex<BTreeMap<String, (Value, DataClass)>>,
    docs: Mutex<BTreeMap<String, IndexDocument>>,
    replies: Mutex<VecDeque<Reply>>,
    seen: Mutex<Vec<LanguageRequest>>,
    embeddings: Mutex<Vec<EmbeddingRequest>>,
    during_language: Mutex<Option<DuringCall>>,
    during_compare_and_set: Mutex<Option<DuringCall>>,
    language_down: AtomicBool,
    embedding_down: AtomicBool,
    embedding_pending: AtomicBool,
    erasures: AtomicU64,
}

/// What a test runs while the next language call is in flight: an edit, an
/// erase, or anything else the test needs to interleave.
type DuringCall = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

/// One queued language answer, in the order the test queued it.
enum Reply {
    /// The text the model answers with.
    Text(String),
    /// A model that never answers.
    Silence,
}

impl std::fmt::Debug for MockHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MockHost")
            .field("dir", &self.dir)
            .field("keys", &self.kv.lock().len())
            .field("documents", &self.docs.lock().len())
            .finish()
    }
}

impl MockHost {
    /// A host keeping its plugin's data under `dir`.
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            kv: Mutex::new(BTreeMap::new()),
            docs: Mutex::new(BTreeMap::new()),
            replies: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
            embeddings: Mutex::new(Vec::new()),
            during_language: Mutex::new(None),
            during_compare_and_set: Mutex::new(None),
            language_down: AtomicBool::new(false),
            embedding_down: AtomicBool::new(false),
            embedding_pending: AtomicBool::new(false),
            erasures: AtomicU64::new(0),
        }
    }

    /// Writes one memory into the index as a previous run would have, without
    /// asking any model.
    pub(crate) fn seed_memory(
        &self,
        id: &str,
        companion: Option<&str>,
        text: &str,
        metadata: Value,
    ) {
        self.docs.lock().insert(
            id.to_owned(),
            IndexDocument {
                id: id.to_owned(),
                companion_id: companion.map(CompanionId::from),
                data_class: DataClass::Conversation,
                text: text.to_owned(),
                metadata,
                embedding: None,
                embedding_space_id: None,
            },
        );
    }

    /// Writes one KV record, as the host would after a restart.
    pub(crate) fn put_kv(&self, key: &str, value: Value) {
        self.kv
            .lock()
            .insert(key.to_owned(), (value, DataClass::Conversation));
    }

    /// One KV record.
    pub(crate) fn kv(&self, key: &str) -> Option<Value> {
        self.kv.lock().get(key).map(|(value, _)| value.clone())
    }

    /// Every KV key, in order.
    pub(crate) fn kv_keys(&self) -> Vec<String> {
        self.kv.lock().keys().cloned().collect()
    }

    /// The data class one KV record was written with.
    pub(crate) fn kv_class(&self, key: &str) -> Option<DataClass> {
        self.kv.lock().get(key).map(|(_, class)| *class)
    }

    /// Every episodic memory, by id.
    pub(crate) fn docs(&self) -> BTreeMap<String, IndexDocument> {
        self.docs.lock().clone()
    }

    /// Merges `patch` into one memory's metadata.
    pub(crate) fn patch_metadata(&self, id: &str, patch: &Value) {
        let mut docs = self.docs.lock();
        if let Some(document) = docs.get_mut(id)
            && let (Some(metadata), Some(fields)) =
                (document.metadata.as_object_mut(), patch.as_object())
        {
            for (key, value) in fields {
                metadata.insert(key.clone(), value.clone());
            }
        }
    }

    /// Queues one language answer.
    pub(crate) fn queue_reply(&self, text: &str) {
        self.replies.lock().push_back(Reply::Text(text.to_owned()));
    }

    /// Every language request the plugin made, in order.
    pub(crate) fn seen_requests(&self) -> Vec<LanguageRequest> {
        self.seen.lock().clone()
    }

    /// Every embedding request the plugin made, in order.
    pub(crate) fn embedding_requests(&self) -> Vec<EmbeddingRequest> {
        self.embeddings.lock().clone()
    }

    /// Runs `edit` while the next language call is in flight, so a test can let
    /// the person edit the same record the model is about to rewrite, or erase
    /// everything the reflection was built on.
    pub(crate) fn edit_during_next_call(
        &self,
        edit: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        *self.during_language.lock() = Some(Box::new(edit));
    }

    /// Moves the host's own erase counter on, as the kernel does when history is
    /// erased or a companion is deleted.
    pub(crate) fn bump_erase_generation(&self) {
        self.erasures.fetch_add(1, Ordering::SeqCst);
    }

    /// Runs `edit` while the next compare and set is in flight, so a test can
    /// land a write between a read and the write that follows it.
    pub(crate) fn edit_before_compare_and_set(
        &self,
        edit: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        *self.during_compare_and_set.lock() = Some(Box::new(edit));
    }

    /// Queues one language call that never answers, as a model that hangs does.
    pub(crate) fn queue_silence(&self) {
        self.replies.lock().push_back(Reply::Silence);
    }

    /// One compare and set, under the KV lock.
    fn compare_and_set_now(
        &self,
        key: &str,
        expected: &Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> bool {
        let mut kv = self.kv.lock();
        let held = kv.get(key).map(|(value, _)| value.clone());
        if held != *expected {
            return false;
        }
        match new {
            Some(value) => {
                kv.insert(key.to_owned(), (value, data_class));
            }
            None => {
                kv.remove(key);
            }
        }
        true
    }

    /// Makes every language call fail.
    pub(crate) fn take_language_down(&self) {
        self.language_down.store(true, Ordering::SeqCst);
    }

    /// Lets the language model answer again, as a provider that came back does.
    pub(crate) fn bring_language_up(&self) {
        self.language_down.store(false, Ordering::SeqCst);
    }

    /// Makes every embedding call fail.
    pub(crate) fn take_embedding_down(&self) {
        self.embedding_down.store(true, Ordering::SeqCst);
    }

    /// Makes every embedding call hang, as a provider that is too slow does.
    pub(crate) fn never_answer_embeddings(&self) {
        self.embedding_pending.store(true, Ordering::SeqCst);
    }
}

impl HostContext for MockHost {
    fn storage_get(&self, key: &str) -> BoxFuture<'_, Result<Option<Value>>> {
        let value = self.kv.lock().get(key).map(|(value, _)| value.clone());
        Box::pin(async move { Ok(value) })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, Result<()>> {
        self.kv.lock().insert(key.to_owned(), (value, data_class));
        Box::pin(async { Ok(()) })
    }

    fn storage_delete(&self, key: &str) -> BoxFuture<'_, Result<()>> {
        self.kv.lock().remove(key);
        Box::pin(async { Ok(()) })
    }

    /// Writes only when the stored value is still `expected`, under one lock,
    /// so a test sees the same atomic compare and set the host offers.
    fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> BoxFuture<'_, Result<bool>> {
        let edit = self.during_compare_and_set.lock().take();
        let key = key.to_owned();
        Box::pin(async move {
            if let Some(edit) = edit {
                edit().await;
            }
            Ok(self.compare_and_set_now(&key, &expected, new, data_class))
        })
    }

    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, Result<Vec<String>>> {
        let keys: Vec<String> = self
            .kv
            .lock()
            .keys()
            .filter(|key| prefix.is_none_or(|prefix| key.starts_with(prefix)))
            .cloned()
            .collect();
        Box::pin(async move { Ok(keys) })
    }

    fn model_language(
        &self,
        request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, Result<LanguageResponse>> {
        self.seen.lock().push(request);
        let edit = self.during_language.lock().take();
        let down = self.language_down.load(Ordering::SeqCst);
        Box::pin(async move {
            // The test's own work happens here, while this "model" is in flight.
            if let Some(edit) = edit {
                edit().await;
            }
            if down {
                return Err(anyhow::anyhow!("the mock model is down"));
            }
            let answer = self.replies.lock().pop_front();
            match answer {
                Some(Reply::Text(text)) => Ok(LanguageResponse {
                    message: AssistantMessage::new(vec![AssistantContent::text(text)]),
                    usage: None,
                    finish_reason: None,
                    raw_finish_reason: None,
                }),
                Some(Reply::Silence) => std::future::pending().await,
                None => Err(anyhow::anyhow!("the mock model has no answer queued")),
            }
        })
    }

    fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, Result<EmbeddingResponse>> {
        self.embeddings.lock().push(request.clone());
        if self.embedding_pending.load(Ordering::SeqCst) {
            return Box::pin(std::future::pending());
        }
        let answer = if self.embedding_down.load(Ordering::SeqCst) {
            Err(anyhow::anyhow!("the mock embedding model is down"))
        } else {
            Ok(EmbeddingResponse {
                vectors: request
                    .input
                    .iter()
                    .map(|text| vec![text.chars().count() as f32, 1.0])
                    .collect(),
                space_id: "mock-space".to_owned(),
                usage: None,
            })
        };
        Box::pin(async move { answer })
    }

    fn history_search(
        &self,
        _companion_id: &CompanionId,
        _query: &str,
        _limit: Option<u32>,
    ) -> BoxFuture<'_, Result<Vec<HistorySearchHit>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn emit_stimulus(&self, _stimulus: Stimulus) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("ene.memory raises no stimulus")) })
    }

    fn read_blob<'a>(&'a self, _blob_id: &'a BlobId) -> BoxFuture<'a, Result<BlobData>> {
        Box::pin(async { Err(anyhow::anyhow!("ene.memory reads no blob")) })
    }

    fn index_put<'a>(&'a self, document: IndexDocument) -> BoxFuture<'a, Result<()>> {
        self.docs.lock().insert(document.id.clone(), document);
        Box::pin(async { Ok(()) })
    }

    fn index_get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<IndexDocument>>> {
        let document = self.docs.lock().get(id).cloned();
        Box::pin(async move { Ok(document) })
    }

    fn index_delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        self.docs.lock().remove(id);
        Box::pin(async { Ok(()) })
    }

    fn index_search<'a>(&'a self, query: IndexQuery) -> BoxFuture<'a, Result<Vec<IndexHit>>> {
        let text = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let mut hits: Vec<IndexHit> = self
            .docs
            .lock()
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

    fn erase_generation(&self) -> u64 {
        self.erasures.load(Ordering::SeqCst)
    }

    fn data_dir(&self) -> Option<&Path> {
        Some(&self.dir)
    }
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
    let matched = characters
        .iter()
        .filter(|character| text.contains(**character))
        .count();
    let ratio = matched as f32 / characters.len() as f32;
    (ratio >= MATCH_THRESHOLD).then_some(ratio * 0.9)
}

/// One started plugin and the host it runs on.
pub(crate) struct Case {
    pub(crate) host: Arc<MockHost>,
    pub(crate) plugin: Arc<MemoryPlugin>,
    dir: tempfile::TempDir,
}

impl Case {
    /// A plugin started with the default settings.
    pub(crate) async fn new() -> Result<Self> {
        Self::with_settings(Map::new()).await
    }

    /// A plugin started with `settings` saved.
    pub(crate) async fn with_settings(settings: Map<String, Value>) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let host = Arc::new(MockHost::new(dir.path().to_path_buf()));
        let plugin = MemoryPlugin::new();
        let context: Arc<dyn HostContext> = host.clone();
        plugin.initialize(context, settings).await?;
        Ok(Self {
            host,
            plugin: Arc::new(plugin),
            dir,
        })
    }

    /// The plugin's own data directory.
    pub(crate) fn data_dir(&self) -> &Path {
        self.dir.path()
    }

    /// One dialogue turn's contribution.
    pub(crate) async fn turn(&self, companion: &str, text: Option<&str>) -> PromptContribution {
        let input = BeforeTurnInput {
            companion_id: CompanionId::from(companion),
            is_work_session: false,
            work_session_id: None,
            user_text: text.map(str::to_owned),
            recent_summary: None,
            stimulus_text: None,
            context_scopes: Vec::new(),
        };
        worked(self.plugin.before_turn(input).await, "before_turn")
    }

    /// One turn nothing but a stimulus woke: the person said nothing.
    pub(crate) async fn woken_turn(&self, companion: &str, stimulus: &str) -> PromptContribution {
        let input = BeforeTurnInput {
            companion_id: CompanionId::from(companion),
            is_work_session: false,
            work_session_id: None,
            user_text: None,
            recent_summary: None,
            stimulus_text: Some(stimulus.to_owned()),
            context_scopes: Vec::new(),
        };
        worked(self.plugin.before_turn(input).await, "before_turn")
    }

    /// One work session's contribution, acting on `scopes`.
    pub(crate) async fn work_turn(&self, companion: &str, scopes: &[&str]) -> PromptContribution {
        let input = BeforeTurnInput {
            companion_id: CompanionId::from(companion),
            is_work_session: true,
            work_session_id: Some(WorkSessionId::new_uuid()),
            user_text: None,
            recent_summary: None,
            stimulus_text: None,
            context_scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
        };
        worked(self.plugin.before_turn(input).await, "before_turn")
    }

    /// One tool call, as the kernel hands it over.
    pub(crate) async fn tool(
        &self,
        companion: Option<&str>,
        name: &str,
        arguments: Value,
    ) -> ToolCallOutput {
        let call = PluginToolCall {
            name: name.to_owned(),
            arguments,
            scope: None,
            companion_id: companion.map(CompanionId::from),
            asked_by_person: true,
        };
        worked(self.plugin.call_tool(call).await, "the tool call")
    }

    /// One standard action.
    pub(crate) async fn action(&self, name: &str, params: Value) -> Result<Value> {
        self.plugin.invoke_action(name, params).await
    }

    /// The typed failure one standard action answered with.
    pub(crate) async fn action_error(&self, name: &str, params: Value) -> ActionError {
        let error = match self.action(name, params).await {
            Ok(answer) => panic!("the action {name} must fail, but it answered {answer}"),
            Err(error) => error,
        };
        match error.downcast::<ActionError>() {
            Ok(error) => error,
            Err(error) => panic!("the action {name} answered an untyped failure: {error}"),
        }
    }

    /// One compaction over a single-message range.
    pub(crate) async fn compact(&self, companion: &str, end: &MessageId) -> Result<()> {
        let input = OnCompactInput {
            companion_id: CompanionId::from(companion),
            start_message_id: MessageId::new_uuid(),
            end_message_id: end.clone(),
            messages: vec![CompactMessage {
                id: MessageId::new_uuid(),
                speaker_kind: SpeakerKind::User,
                speaker_name: "user".to_owned(),
                text: "星を見るのが好きだよね、この前の写真きれいだった".to_owned(),
                created_at: "2026-01-01T00:00:00Z".to_owned(),
            }],
        };
        self.plugin.on_compact(input).await
    }

    /// One chunk of a range, message by message.
    pub(crate) async fn compact_chunk(&self, input: OnCompactInput) -> Result<()> {
        self.plugin.on_compact(input).await
    }

    /// One history erase.
    pub(crate) async fn erase(&self, scope: EraseScope, companion: Option<&str>) {
        let input = OnHistoryErasedInput {
            scope,
            companion_id: companion.map(CompanionId::from),
        };
        worked(self.plugin.on_history_erased(input).await, "the erase");
    }

    /// One companion deletion.
    pub(crate) async fn delete_companion(&self, companion: &str) {
        let input = OnCompanionDeletedInput {
            companion_id: CompanionId::from(companion),
        };
        worked(
            self.plugin.on_companion_deleted(input).await,
            "the deletion",
        );
    }
}

/// The answer of a call a test may assume succeeded.
fn worked<T>(result: Result<T>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{what} failed: {error}"),
    }
}

/// One chunk of a range, message by message: `lines` are (speaker, text), and
/// every message gets its own id.
pub(crate) fn chunk(companion: &str, lines: &[(&str, &str)]) -> OnCompactInput {
    let messages: Vec<CompactMessage> = lines
        .iter()
        .map(|(speaker, text)| CompactMessage {
            id: MessageId::new_uuid(),
            speaker_kind: SpeakerKind::User,
            speaker_name: (*speaker).to_owned(),
            text: (*text).to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        })
        .collect();
    OnCompactInput {
        companion_id: CompanionId::from(companion),
        start_message_id: messages
            .first()
            .map_or_else(MessageId::new_uuid, |message| message.id.clone()),
        end_message_id: messages
            .last()
            .map_or_else(MessageId::new_uuid, |message| message.id.clone()),
        messages,
    }
}

/// The metadata of one memory, when it is still stored.
pub(crate) fn metadata_of(case: &Case, id: &str) -> Value {
    match case.host.docs().get(id) {
        Some(document) => document.metadata.clone(),
        None => panic!("the memory {id} is no longer stored"),
    }
}

/// The id of the one memory whose text is `text`.
pub(crate) fn memory_id(case: &Case, text: &str) -> String {
    match case
        .host
        .docs()
        .values()
        .find(|document| document.text == text)
    {
        Some(document) => document.id.clone(),
        None => panic!("no memory holds {text}"),
    }
}

/// The paths of every `SKILL.md` under the plugin's data directory.
pub(crate) fn skill_files(case: &Case) -> Vec<String> {
    let mut found = Vec::new();
    collect(case.data_dir(), case.data_dir(), &mut found);
    found.sort();
    found
}

/// Collects every `SKILL.md` under `dir`, as a path relative to `root`.
fn collect(root: &Path, dir: &Path, found: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, found);
        } else if path.file_name().is_some_and(|name| name == "SKILL.md") {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            found.push(relative);
        }
    }
}
