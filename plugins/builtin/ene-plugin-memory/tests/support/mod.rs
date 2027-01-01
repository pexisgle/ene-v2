#![allow(
    clippy::allow_attributes,
    dead_code,
    reason = "shared integration test helpers are used unevenly across test binaries"
)]

//! One started session on the fake host, and the helpers these tests drive it
//! with.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use ene_domain::id::{CompanionId, MessageId};
use ene_domain::types::SpeakerKind;
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{
    BeforeTurnInput, CompactMessage, EraseScope, OnCompactInput, OnCompanionDeletedInput,
    OnHistoryErasedInput, PromptContribution, ToolCallOutput,
};
use ene_plugin_abi::host::{ActionRpcError, BoxFuture, Extension, IndexDocument, PluginToolCall};
use ene_plugin_abi::model::Message;
use ene_plugin_abi::testing::{FakeHost, Responded};
use ene_plugin_memory::{MemoryPlugin, MemorySession};
use serde_json::{Map, Value, json};

/// One started session and the host it runs on.
pub(crate) struct Case {
    pub(crate) host: Arc<FakeHost>,
    pub(crate) plugin: Arc<MemorySession>,
    dir: tempfile::TempDir,
}

impl Case {
    /// A session started with the default settings.
    pub(crate) async fn new() -> Result<Self> {
        Self::with(json!({})).await
    }

    /// A session started with the saved settings `settings` holds.
    pub(crate) async fn with(settings: Value) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let host = FakeHost::new();
        host.set_data_dir(dir.path());
        let host = Arc::new(host);
        let plugin = MemoryPlugin::new();
        let settings: Map<String, Value> = settings.as_object().cloned().unwrap_or_default();
        let session = plugin.start_session(host.context(), settings);
        Ok(Self {
            host,
            plugin: Arc::new(session),
            dir,
        })
    }

    /// The plugin's own data directory.
    pub(crate) fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Writes one KV record as an earlier run would have.
    pub(crate) fn seed(&self, key: &str, value: Value) {
        self.host.seed(key, value);
    }

    /// Writes one `Mind` record as an earlier run would have.
    pub(crate) fn seed_mind(
        &self,
        companion: &str,
        emotion: &str,
        relationship: &str,
        stamp: &str,
    ) {
        self.seed(
            &format!("mind/{companion}"),
            json!({
                "companion_id": companion,
                "emotion": emotion,
                "relationship": relationship,
                "tendency": "",
                "interest": "",
                "revision": 1,
                "updated_at": stamp,
                "emotion_at": stamp
            }),
        );
    }

    /// Writes one memory into the index as an earlier run would have.
    pub(crate) fn seed_memory(&self, id: &str, companion: Option<&str>, text: &str) {
        let metadata = json!({
            "importance": 6.0,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "last_accessed_at": "2026-01-01T00:00:00Z"
        });
        self.seed_document(id, companion, text, metadata);
    }

    /// Writes one index document with `metadata` as an earlier run would have.
    pub(crate) fn seed_document(
        &self,
        id: &str,
        companion: Option<&str>,
        text: &str,
        metadata: Value,
    ) {
        self.host.seed_document(IndexDocument {
            id: id.to_owned(),
            companion_id: companion.map(CompanionId::from),
            data_class: DataClass::Conversation,
            text: text.to_owned(),
            metadata,
            embedding: None,
            embedding_space_id: None,
        });
    }

    /// Replaces the bookkeeping of one stored memory.
    pub(crate) fn patch_metadata(&self, id: &str, patch: &Value) {
        let mut document = document(self, id);
        if let (Some(metadata), Some(fields)) =
            (document.metadata.as_object_mut(), patch.as_object())
        {
            for (key, value) in fields {
                metadata.insert(key.clone(), value.clone());
            }
        }
        self.host.seed_document(document);
    }

    /// Runs `edit` while the next language call is in flight.
    pub(crate) fn edit_during_next_call(
        &self,
        edit: impl FnOnce() -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        let mut edit = Some(edit);
        self.host.respond(move |_request| {
            let edit = edit.take();
            Box::pin(async move {
                if let Some(edit) = edit {
                    edit().await;
                }
                Responded::Queued
            })
        });
    }

    /// One dialogue turn's contribution.
    pub(crate) async fn turn(&self, companion: &str, text: Option<&str>) -> PromptContribution {
        let mut input = self.input(companion);
        input.user_text = text.map(str::to_owned);
        self.before(input).await
    }

    /// One turn nothing but a stimulus woke.
    pub(crate) async fn woken_turn(&self, companion: &str, stimulus: &str) -> PromptContribution {
        let mut input = self.input(companion);
        input.stimulus_text = Some(stimulus.to_owned());
        self.before(input).await
    }

    /// One work session's contribution, acting on `scopes`.
    pub(crate) async fn work_turn(&self, companion: &str, scopes: &[&str]) -> PromptContribution {
        let mut input = self.input(companion);
        input.is_work_session = true;
        input.context_scopes = scopes.iter().map(|scope| (*scope).to_owned()).collect();
        self.before(input).await
    }

    /// One dialogue turn with nothing set yet.
    fn input(&self, companion: &str) -> BeforeTurnInput {
        BeforeTurnInput {
            companion_id: CompanionId::from(companion),
            is_work_session: false,
            user_text: None,
            recent_summary: None,
            stimulus_text: None,
            context_scopes: Vec::new(),
        }
    }

    /// One `before_turn` the test assumes succeeded.
    async fn before(&self, input: BeforeTurnInput) -> PromptContribution {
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

    /// One `memory` tool call with `action` and its own arguments.
    pub(crate) async fn memory(&self, companion: &str, arguments: Value) -> ToolCallOutput {
        self.tool(Some(companion), "memory", arguments).await
    }

    /// One `remember` call the test assumes succeeded.
    pub(crate) async fn remember(&self, companion: &str, text: &str, importance: f64) {
        let call = json!({ "action": "remember", "text": text, "importance": importance });
        ok(&self.memory(companion, call).await);
    }

    /// One `update_premise` call the test assumes succeeded.
    pub(crate) async fn premise(&self, companion: &str, scope: &str, text: &str) {
        let call = json!({ "action": "update_premise", "text": text, "scope": scope });
        ok(&self.memory(companion, call).await);
    }

    /// One standard action.
    pub(crate) async fn action(&self, name: &str, params: Value) -> Result<Value> {
        self.plugin
            .invoke_action(name.to_owned(), params)
            .await
            .map_err(ActionRpcError::into_anyhow)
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
    pub(crate) async fn compact(&self, companion: &str) -> Result<()> {
        self.compact_chunk(chunk(companion, &[("user", "星を見るのが好きだよね")]))
            .await
    }

    /// One chunk of a range, message by message.
    pub(crate) async fn compact_chunk(&self, input: OnCompactInput) -> Result<()> {
        Ok(self.plugin.on_compact(input).await?)
    }

    /// One history erase the test assumes succeeded.
    pub(crate) async fn erase(&self, scope: EraseScope, companion: Option<&str>) {
        let input = OnHistoryErasedInput {
            scope,
            companion_id: companion.map(CompanionId::from),
        };
        worked(self.plugin.on_history_erased(input).await, "the erase");
    }

    /// One companion deletion the test assumes succeeded.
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
fn worked<T, E: std::fmt::Display>(result: std::result::Result<T, E>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{what} failed: {error}"),
    }
}

/// The text of a tool answer a test expects to have worked.
pub(crate) fn ok(answer: &ToolCallOutput) -> String {
    assert!(!answer.is_error, "{}", answer.text);
    answer.text.clone()
}

/// The text of a tool answer a test expects to have been refused.
pub(crate) fn failed(answer: &ToolCallOutput) -> String {
    assert!(answer.is_error, "{}", answer.text);
    answer.text.clone()
}

/// The head and tail of one contribution, as one string a test can search.
pub(crate) fn shown(contribution: &PromptContribution) -> String {
    format!(
        "{}{}",
        contribution.static_prefix.clone().unwrap_or_default(),
        contribution.dynamic_tail.clone().unwrap_or_default()
    )
}

/// The tail of one contribution, or nothing.
pub(crate) fn tail(contribution: &PromptContribution) -> String {
    contribution.dynamic_tail.clone().unwrap_or_default()
}

/// The cached head of one contribution, or nothing.
pub(crate) fn head(contribution: &PromptContribution) -> String {
    contribution.static_prefix.clone().unwrap_or_default()
}

/// The text of one model message, block by block.
pub(crate) fn message_text(message: &Message) -> String {
    match message {
        Message::System { content } => content.clone(),
        Message::User { content } => content
            .iter()
            .filter_map(|part| part.as_text().map(str::to_owned))
            .collect::<Vec<_>>()
            .join("\n"),
        other => format!("{other:?}"),
    }
}

/// One chunk of a range: `lines` are (speaker, text), each message with an id.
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
        start_message_id: messages[0].id.clone(),
        end_message_id: messages[messages.len() - 1].id.clone(),
        messages,
        companion_id: CompanionId::from(companion),
    }
}

/// One stored KV record a test expects to find.
pub(crate) fn record(case: &Case, key: &str) -> Value {
    match case.host.get(key) {
        Some(value) => value,
        None => panic!("the record {key} is not stored"),
    }
}

/// One stored memory's index document.
pub(crate) fn document(case: &Case, id: &str) -> IndexDocument {
    match case.host.document(id) {
        Some(document) => document,
        None => panic!("the memory {id} is not stored"),
    }
}

/// The metadata of one stored memory.
pub(crate) fn metadata(case: &Case, id: &str) -> Value {
    document(case, id).metadata
}

/// The one stored memory, when a test made exactly one.
pub(crate) fn only_memory(case: &Case) -> IndexDocument {
    match case.host.documents().into_values().next() {
        Some(document) => document,
        None => panic!("no memory is stored"),
    }
}

/// The id of the one memory whose text is `text`.
pub(crate) fn memory_id(case: &Case, text: &str) -> String {
    match case
        .host
        .documents()
        .values()
        .find(|document| document.text == text)
    {
        Some(document) => document.id.clone(),
        None => panic!("no memory holds {text}"),
    }
}

/// The array one JSON field holds.
pub(crate) fn array(value: &Value, field: &str) -> Vec<Value> {
    match value[field].as_array() {
        Some(items) => items.clone(),
        None => panic!("{field} is not an array: {value}"),
    }
}

/// The string one JSON field holds.
pub(crate) fn text(value: &Value, field: &str) -> String {
    match value[field].as_str() {
        Some(text) => text.to_owned(),
        None => panic!("{field} is not a string: {value}"),
    }
}

/// The `SKILL.md` files under the plugin's data directory, relative to it.
pub(crate) fn skill_files(case: &Case) -> Vec<String> {
    let mut found = Vec::new();
    collect(case.dir(), case.dir(), &mut found);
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
            let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
            found.push(relative.replace('\\', "/"));
        }
    }
}
