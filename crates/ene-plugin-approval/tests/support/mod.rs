//! A `HostContext` that keeps everything in memory, so the plugin is driven
//! through the same contract the host uses: its own KV, its model slot and its
//! actions.
//!
//! Nothing inside the plugin is reached around: every assertion reads what the
//! plugin stored, which model calls it made, or what it answered.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use ene_domain::id::{BlobId, CompanionId, WorkSessionId};
use ene_domain::safety::{
    Answerer, ApprovalAnswer, CallScope, CallTarget, ConversationTurn, FrozenCall,
    ToolApprovalContext,
};
use ene_domain::types::{LocalizedText, Risk, SpeakerKind, ToolAnnotations, ToolDef, WorkOrigin};
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{BeforeToolInput, BeforeToolVerdict};
use ene_plugin_abi::host::{BlobData, BoxFuture, HostContext, HostPlugin, LanguageDeltaSink};
use ene_plugin_abi::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, LanguageRequest,
    LanguageResponse,
};
use ene_plugin_approval::ApprovalPlugin;
use serde_json::{Map, Value};

/// The words a classification prompt carries, so the mock can answer one
/// without using up the answer meant for the screening that follows it.
const CLASSIFY_MARK: &str = "Classify one tool";

/// One canned answer of the mock decision model.
#[derive(Clone, Debug)]
pub(crate) enum Reply {
    /// The model answers with this text.
    Answer(String),
    /// The model fails, as a connection error does.
    Fail(String),
    /// The model never answers, as a busy local model does.
    Hang,
}

/// A host context that keeps its store, its model answers and its prompts in
/// memory.
#[derive(Default)]
pub(crate) struct MockHost {
    storage: Mutex<BTreeMap<String, Value>>,
    classes: Mutex<BTreeMap<String, DataClass>>,
    replies: Mutex<VecDeque<Reply>>,
    class_reply: Mutex<Option<Reply>>,
    classified: Mutex<usize>,
    requests: Mutex<Vec<LanguageRequest>>,
}

impl std::fmt::Debug for MockHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MockHost")
            .field("keys", &self.storage())
            .finish_non_exhaustive()
    }
}

impl MockHost {
    /// A host that answers nothing yet.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A host whose model answers `replies`, in order.
    pub(crate) fn with_replies(replies: impl IntoIterator<Item = Reply>) -> Self {
        let host = Self::default();
        host.replies
            .lock()
            .expect("the replies lock")
            .extend(replies);
        host
    }

    /// The same host, answering every MCP tool classification with `class`.
    pub(crate) fn classifying(self, class: &str) -> Self {
        *self.class_reply.lock().expect("the class lock") =
            Some(Reply::Answer(format!("{{\"class\": \"{class}\"}}")));
        self
    }

    /// The same host, whose classifier fails.
    pub(crate) fn misfiling(self) -> Self {
        *self.class_reply.lock().expect("the class lock") =
            Some(Reply::Fail("the classifier is offline".to_owned()));
        self
    }

    fn lock<'a, T>(guard: &'a Mutex<T>) -> MutexGuard<'a, T> {
        guard.lock().expect("the mock host is not poisoned")
    }

    fn storage(&self) -> BTreeMap<String, Value> {
        Self::lock(&self.storage).clone()
    }

    /// How many model calls the plugin has made.
    pub(crate) fn model_calls(&self) -> usize {
        Self::lock(&self.requests).len()
    }

    /// How many of those calls asked to classify a tool.
    pub(crate) fn classifications(&self) -> usize {
        *Self::lock(&self.classified)
    }

    /// Every model call the plugin made, in order.
    pub(crate) fn requests(&self) -> Vec<LanguageRequest> {
        Self::lock(&self.requests).clone()
    }

    /// Every prompt the plugin sent, as the JSON of its messages.
    pub(crate) fn prompts(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|request| serde_json::to_string(&request.messages).unwrap_or_default())
            .collect()
    }

    /// The last prompt the plugin sent.
    pub(crate) fn last_prompt(&self) -> String {
        self.prompts().last().cloned().unwrap_or_default()
    }

    /// The text of the last prompt, as the model reads it rather than as the
    /// JSON of the request escapes it.
    pub(crate) fn last_text(&self) -> String {
        let Ok(messages) = serde_json::from_str::<Value>(&self.last_prompt()) else {
            return String::new();
        };
        messages
            .get(0)
            .and_then(|message| message.get("content"))
            .and_then(|content| content.get(0))
            .and_then(|block| block.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// Every key the plugin holds.
    pub(crate) fn keys(&self) -> Vec<String> {
        Self::lock(&self.storage).keys().cloned().collect()
    }

    /// How many keys sit under `prefix`.
    pub(crate) fn count(&self, prefix: &str) -> usize {
        self.keys()
            .iter()
            .filter(|key| key.starts_with(prefix))
            .count()
    }

    /// One stored value.
    pub(crate) fn get(&self, key: &str) -> Option<Value> {
        Self::lock(&self.storage).get(key).cloned()
    }

    /// The data class one value was saved with.
    pub(crate) fn data_class(&self, key: &str) -> Option<DataClass> {
        Self::lock(&self.classes).get(key).copied()
    }

    /// Puts one value in the store before the plugin starts, as an earlier run
    /// would have left it.
    pub(crate) fn seed(&self, key: &str, value: Value) {
        Self::lock(&self.storage).insert(key.to_owned(), value);
        Self::lock(&self.classes).insert(key.to_owned(), DataClass::Settings);
    }
}

impl HostContext for MockHost {
    fn storage_get(&self, key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>> {
        let found = Self::lock(&self.storage).get(key).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Self::lock(&self.storage).insert(key.to_owned(), value);
        Self::lock(&self.classes).insert(key.to_owned(), data_class);
        Box::pin(async { Ok(()) })
    }

    fn storage_delete(&self, key: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        Self::lock(&self.storage).remove(key);
        Self::lock(&self.classes).remove(key);
        Box::pin(async { Ok(()) })
    }

    /// Writes only when the stored value is still `expected`, with both locks
    /// held, so a test sees the same atomic compare and set the host offers.
    fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>> {
        {
            let mut storage = Self::lock(&self.storage);
            let mut classes = Self::lock(&self.classes);
            let held = storage.get(key).cloned();
            if held != expected {
                return Box::pin(async { Ok(false) });
            }
            match new {
                Some(value) => {
                    storage.insert(key.to_owned(), value);
                    classes.insert(key.to_owned(), data_class);
                }
                None => {
                    storage.remove(key);
                    classes.remove(key);
                }
            }
        }
        Box::pin(async { Ok(true) })
    }

    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
        let prefix = prefix.map(str::to_owned);
        let keys: Vec<String> = Self::lock(&self.storage)
            .keys()
            .filter(|key| {
                prefix
                    .as_deref()
                    .is_none_or(|prefix| key.starts_with(prefix))
            })
            .cloned()
            .collect();
        Box::pin(async move { Ok(keys) })
    }

    fn model_language(
        &self,
        request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        let prompt = serde_json::to_string(&request.messages).unwrap_or_default();
        let classifying = prompt.contains(CLASSIFY_MARK);
        Self::lock(&self.requests).push(request);
        let reply = if classifying {
            *Self::lock(&self.classified) += 1;
            let fixed = Self::lock(&self.class_reply).clone();
            fixed.or_else(|| Self::lock(&self.replies).pop_front())
        } else {
            Self::lock(&self.replies).pop_front()
        };
        Box::pin(async move {
            match reply {
                Some(Reply::Answer(text)) => Ok(LanguageResponse {
                    message: AssistantMessage::new(vec![AssistantContent::text(text)]),
                    usage: None,
                    finish_reason: None,
                    raw_finish_reason: None,
                }),
                Some(Reply::Fail(message)) => Err(anyhow::anyhow!("{message}")),
                Some(Reply::Hang) => {
                    std::future::pending::<anyhow::Result<LanguageResponse>>().await
                }
                None => Err(anyhow::anyhow!("the mock model has no reply left")),
            }
        })
    }

    fn model_embedding(
        &self,
        _request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
        Box::pin(async { Err(anyhow::anyhow!("this mock embeds nothing")) })
    }

    fn history_search(
        &self,
        _companion_id: &CompanionId,
        _query: &str,
        _limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<ene_plugin_abi::host::HistorySearchHit>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn emit_stimulus(
        &self,
        _stimulus: ene_domain::safety::Stimulus,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn read_blob<'a>(&'a self, _blob_id: &'a BlobId) -> BoxFuture<'a, anyhow::Result<BlobData>> {
        Box::pin(async { Err(anyhow::anyhow!("this mock keeps no blobs")) })
    }

    fn data_dir(&self) -> Option<&Path> {
        None
    }
}

/// One frozen call in one work session.
pub(crate) fn call_in(session: &WorkSessionId, tool: &str, arguments: Value) -> FrozenCall {
    FrozenCall::new(
        CallTarget::Core,
        tool.to_owned(),
        arguments,
        CallScope::WorkRun {
            session_id: session.clone(),
            run_id: ene_domain::id::WorkRunId::new_uuid(),
        },
    )
}

/// One approval context of one work session.
pub(crate) fn context_of(session: WorkSessionId, origin: WorkOrigin) -> ToolApprovalContext {
    ToolApprovalContext {
        work_session_id: session,
        goal: "tidy the report folder".to_owned(),
        origin,
        recent_observation_text: Some("the folder lists three drafts".to_owned()),
        recent_blob_ids: Vec::new(),
        recent_turns: vec![ConversationTurn {
            speaker_kind: SpeakerKind::User,
            speaker_name: "me".to_owned(),
            text: "please send the report".to_owned(),
        }],
        answer: None,
        tool: None,
        work_folders: Vec::new(),
    }
}

/// One call in a fresh work session, started by the person.
pub(crate) fn input(tool: &str, arguments: Value) -> BeforeToolInput {
    input_of(&WorkSessionId::new_uuid(), tool, arguments)
}

/// One call in a named work session.
pub(crate) fn input_of(session: &WorkSessionId, tool: &str, arguments: Value) -> BeforeToolInput {
    BeforeToolInput {
        call: call_in(session, tool, arguments),
        context: context_of(session.clone(), WorkOrigin::User),
    }
}

/// The same call again, this time answered on a confirmation card.
pub(crate) fn answered(
    mut input: BeforeToolInput,
    answerer: Answerer,
    choice: Option<&str>,
) -> BeforeToolInput {
    input.context.answer = Some(ApprovalAnswer {
        answerer,
        choice_id: choice.map(str::to_owned),
    });
    input
}

/// The ids of the buttons a confirmation offers, in the order it offers them.
pub(crate) fn choice_ids(verdict: &BeforeToolVerdict) -> Vec<String> {
    match verdict {
        BeforeToolVerdict::Ask(ask) => ask.choices.iter().map(|choice| choice.id.clone()).collect(),
        other => panic!("{other:?} is not a confirmation"),
    }
}

/// The English line under one button of a confirmation.
pub(crate) fn choice_detail(verdict: &BeforeToolVerdict, id: &str) -> String {
    match verdict {
        BeforeToolVerdict::Ask(ask) => ask
            .choices
            .iter()
            .find(|choice| choice.id == id)
            .and_then(|choice| choice.detail.as_ref())
            .map_or_else(String::new, |detail| detail.resolve("en").to_owned()),
        other => panic!("{other:?} is not a confirmation"),
    }
}

/// The same call, with the given work origin.
pub(crate) fn originated(mut input: BeforeToolInput, origin: WorkOrigin) -> BeforeToolInput {
    input.context.origin = origin;
    input
}

/// The same call, with the definition its tool declares.
pub(crate) fn declares(mut input: BeforeToolInput, tool: ToolDef) -> BeforeToolInput {
    input.context.tool = Some(tool);
    input
}

/// The same call, in a work session whose work folders are these.
pub(crate) fn in_folders(mut input: BeforeToolInput, folders: &[&str]) -> BeforeToolInput {
    input.context.work_folders = folders.iter().map(|folder| (*folder).to_owned()).collect();
    input
}

/// One tool declaration with the risk its source gives it.
pub(crate) fn declaring(name: &str, risk: Risk) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        title: LocalizedText::ja_en("ツール", "Tool"),
        description: String::new(),
        input_schema: serde_json::json!({ "type": "object" }),
        exposure: ene_domain::types::ToolExposure::Work,
        risk,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: None,
        subjects: Vec::new(),
        immediate: false,
    }
}

/// One tool declaration that only carries the MCP annotations.
pub(crate) fn annotated(name: &str, annotations: ToolAnnotations) -> ToolDef {
    ToolDef {
        annotations: Some(annotations),
        ..declaring(name, Risk::Mutating)
    }
}

/// A tool declaration that runs a command line.
pub(crate) fn commanding(name: &str, risk: Risk) -> ToolDef {
    ToolDef {
        command: true,
        ..declaring(name, risk)
    }
}

/// Settings as the host hands them over.
pub(crate) fn settings_of(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// A started plugin, with `settings` as the person saved them.
pub(crate) async fn start(host: Arc<MockHost>, settings: Value) -> ApprovalPlugin {
    let plugin = ApprovalPlugin::new();
    plugin
        .initialize(host, settings_of(&settings))
        .await
        .expect("the plugin starts");
    plugin
}

/// A throwaway session id, for a test that does not reuse one.
pub(crate) fn session() -> WorkSessionId {
    WorkSessionId::new_uuid()
}
