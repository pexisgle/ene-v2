//! The host side of the contract: [`HostPlugin`] is what every built-in
//! Rust plugin (`crates/ene-plugin-*`) implements, [`Extension`] is the hooks,
//! tools and actions it offers, [`ModelProvider`] its model connections,
//! [`WorkHarness`] how it carries out a work run, and [`HostContext`] the
//! callback surface the host hands a plugin.
//!
//! Everything runs in the host's own process, so a plugin shares the host's
//! single `rusqlite` store through [`HostContext`] (namespaced KV, the
//! Japanese hybrid search index, a [`BlobReader`]) and speaks `rig-core`'s
//! native model types: no DTO round trip loses a type, a signature or an
//! image, and `cargo deny` keeps the kernel and the store out of the plugins.
//! All traits are object-safe and async through [`BoxFuture`].

use crate::descriptor::{DataClass, PluginDescriptor};
use crate::hooks::{
    AfterToolInput, BeforeToolInput, BeforeToolVerdict, BeforeTurnInput, OnCompactInput,
    OnCompanionDeletedInput, OnHistoryErasedInput, OnStimulusInput, OnStimulusOutput,
    PromptContribution, ToolCallOutput,
};
use crate::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageDelta, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo, SttRequest,
    SttResponse, TtsRequest, TtsResponse,
};
use ene_domain::id::{BlobId, CompanionId, MessageId, WorkRunId, WorkSessionId};
use ene_domain::safety::{CallScope, Stimulus};
use ene_domain::types::{LocalizedText, ToolDef, WorkOrigin};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::{Arc, RwLock};

/// The boxed future every async method of this crate returns.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// One blob's bytes and media type, as a plugin reads them from the host's
/// `BlobStore`. The bytes belong to the host: a plugin reads them, never
/// rewrites them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobData {
    pub bytes: Vec<u8>,
    pub media_type: String,
}

/// The host's read handle on its `BlobStore`, so a plugin that needs an
/// image's bytes asks for them by [`BlobId`] instead of being handed every
/// byte of every message.
///
/// A blob the host no longer holds (an erased interaction, an expired
/// observation) answers an error, not empty data.
pub trait BlobReader: Send + Sync {
    fn read_blob<'a>(&'a self, blob_id: &'a BlobId) -> BoxFuture<'a, anyhow::Result<BlobData>>;
}

/// One document of a plugin's own hybrid search index (`plugin_index`):
/// namespaced by plugin id, and by the data class and companion it belongs
/// to.
///
/// Leaving `data_class` out files the document as `conversation`, which a
/// history erase removes: forgetting too much is chosen over keeping a
/// conversation the person erased.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IndexDocument {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    #[serde(default)]
    pub data_class: DataClass,
    /// The searchable text: Japanese unigram and bigram FTS5 reads it, so a
    /// one-character query still hits.
    pub text: String,
    #[serde(default)]
    pub metadata: Value,
    /// The embedding of `text`, when the plugin embedded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
    /// The vector space `embedding` lives in: vectors of another space are
    /// never compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_space_id: Option<String>,
}

/// One hybrid search over a plugin's own index: full-text, vector, or both,
/// the two scores merged.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IndexQuery {
    /// Only this companion's documents, plus the shared ones when
    /// `include_shared` is set; `None` applies no companion filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    /// Also read the shared (`companion_id: None`) documents alongside the
    /// companion's own, never another companion's private ones.
    #[serde(default)]
    pub include_shared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_space_id: Option<String>,
    /// The most hits to return.
    pub limit: usize,
    /// How many documents of a plain listing to skip. It is honoured when the
    /// query has neither text nor embedding, so a page that reads the same
    /// unchanged documents again never repeats or skips one.
    #[serde(default)]
    pub offset: u32,
}

/// One hit of [`HostContext::index_search`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IndexHit {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    pub text: String,
    #[serde(default)]
    pub metadata: Value,
    /// How well the document answered the query, higher first.
    pub score: f32,
}

/// One hit of a `host/history.search` call: read-only search over the
/// companion's own timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistorySearchHit {
    pub message_id: MessageId,
    pub speaker_name: String,
    pub text: String,
    pub created_at: String,
}

/// One tool call a plugin asks the host to run (`host/tool.call`). The call
/// goes through the same hook and approval pipeline as any other tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostToolCallRequest {
    /// The work run the call belongs to, when a work harness asks.
    #[serde(default)]
    pub run_id: Option<WorkRunId>,
    pub tool_name: String,
    pub arguments: Value,
}

/// One tool found by `host/tool.search` (progressive disclosure).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolSearchHit {
    pub name: String,
    pub title: LocalizedText,
    pub description: String,
}

/// A progress report of a running work run (`host/work.report`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkReportInput {
    pub run_id: WorkRunId,
    pub text: String,
    #[serde(default)]
    pub details: Option<Value>,
}

/// A question a work run asks the person (`host/work.ask`). The head puts it
/// in the companion's own words.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkAskInput {
    pub run_id: WorkRunId,
    pub question: String,
    #[serde(default)]
    pub choices: Vec<String>,
}

/// The person's answer to a [`WorkAskInput`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkAskOutput {
    pub answer: String,
    /// The chosen choice, when the answer picked one.
    #[serde(default)]
    pub choice_id: Option<String>,
}

/// The checkpoint state a work run saves for the next run or a restart
/// (`host/work.save_state`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkSaveStateInput {
    pub run_id: WorkRunId,
    pub state: Value,
}

/// How a work run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkFinishStatus {
    Completed,
    Failed,
    Cancelled,
}

/// The result a work run returns to end itself (`host/work.finish`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkFinishInput {
    pub run_id: WorkRunId,
    pub status: WorkFinishStatus,
    pub summary: String,
    #[serde(default)]
    pub result: Option<Value>,
}

/// One run of a work harness (`work/start`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkStartInput {
    pub session_id: WorkSessionId,
    pub run_id: WorkRunId,
    pub companion_id: CompanionId,
    pub instruction: String,
    pub origin: WorkOrigin,
    /// The model slot to work with, when the harness declared one.
    #[serde(default)]
    pub model_slot: Option<String>,
    pub available_tools: Vec<ToolDef>,
    /// The procedure notes `before_turn` attached for the hands.
    #[serde(default)]
    pub prompt_tail: Option<String>,
    /// The state a previous run or restart saved.
    #[serde(default)]
    pub saved_state: Option<Value>,
}

/// An additional instruction for a running work run (`work/input`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkInputRequest {
    pub run_id: WorkRunId,
    pub instruction: String,
}

/// One tool call the host asks a plugin to execute (`tool/call`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginToolCall {
    pub name: String,
    pub arguments: Value,
    /// The run or turn the call belongs to.
    #[serde(default)]
    pub scope: Option<CallScope>,
    /// The calling companion, when the kernel knows it from its context; a
    /// `head_pinned` tool reads it to act for the right companion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_id: Option<CompanionId>,
    /// Whether the turn that made the call answers the person's own words, as
    /// opposed to something a stimulus woke the companion for.
    #[serde(default)]
    pub asked_by_person: bool,
}

/// What a `provider/probe` call found out about a connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderProbeResult {
    pub reachable: bool,
    #[serde(default)]
    pub detail: Option<String>,
    /// The models the probe listed, when it got that far.
    #[serde(default)]
    pub models: Vec<ProviderModelInfo>,
}

/// The sink a streaming language call pushes deltas into. Deliberately a
/// cheap synchronous callback: a streaming provider must not allocate a
/// future per token.
pub trait LanguageDeltaSink: Send + Sync {
    /// Called for every streamed delta, in order.
    fn on_delta(&self, delta: LanguageDelta);
}

/// The callback surface the host hands every plugin. All methods are
/// cancellable jobs on the host side; a plugin must not assume a call
/// completes after its plugin is shut down.
pub trait HostContext: Send + Sync {
    /// Reads one key from the plugin's own KV area.
    fn storage_get(&self, key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>>;

    /// Writes one key of the plugin's own KV area. `data_class` decides
    /// whether a history erase removes the value.
    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Deletes one key of the plugin's own KV area.
    fn storage_delete(&self, key: &str) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Writes one key of the plugin's own KV area only when it still holds
    /// `expected`, and answers whether it applied.
    ///
    /// `expected: None` means the key is absent, and `new: None` deletes the
    /// key: one transaction, so two writers that compare against the same value
    /// cannot both win. This is the only way a plugin updates a value it read
    /// earlier without losing another writer's change.
    fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>>;

    /// Lists the plugin's own keys, optionally only under `prefix`.
    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>>;

    /// Calls a language model through a declared `model_slots` slot (or the
    /// host's shared `decision` slot). Streamed deltas go to `sink` when one
    /// is given.
    fn model_language(
        &self,
        request: LanguageRequest,
        sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>>;

    /// Calls an embedding model through a declared slot.
    fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>>;

    /// Read-only full-text search over one companion's own timeline.
    fn history_search(
        &self,
        companion_id: &CompanionId,
        query: &str,
        limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<HistorySearchHit>>>;

    /// Emits a stimulus into the attention layer. Only for plugins that
    /// declared `stimulus_sources: true`.
    fn emit_stimulus(&self, stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Reads one blob of the host's `BlobStore` by id.
    ///
    /// Defaults to unsupported: a host without a blob store says so instead
    /// of handing back empty bytes.
    fn read_blob<'a>(&'a self, _blob_id: &'a BlobId) -> BoxFuture<'a, anyhow::Result<BlobData>> {
        Box::pin(async { Err(unsupported("host/blob.read")) })
    }

    /// Writes one document into the plugin's own hybrid search index.
    ///
    /// Defaults to unsupported, so a plugin that only keeps keys in
    /// [`HostContext::storage_set`] need not implement an index.
    fn index_put<'a>(&'a self, _document: IndexDocument) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("host/index.put")) })
    }

    /// Reads one document of the plugin's own index by id.
    fn index_get<'a>(
        &'a self,
        _id: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<IndexDocument>>> {
        Box::pin(async { Err(unsupported("host/index.get")) })
    }

    /// Deletes one document of the plugin's own index by id.
    fn index_delete<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("host/index.delete")) })
    }

    /// Searches the plugin's own index, full-text, vector, or both.
    fn index_search<'a>(
        &'a self,
        _query: IndexQuery,
    ) -> BoxFuture<'a, anyhow::Result<Vec<IndexHit>>> {
        Box::pin(async { Err(unsupported("host/index.search")) })
    }

    /// The host's configured IANA timezone (e.g. `Asia/Tokyo`, or `UTC`).
    fn host_timezone(&self) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(async { Ok("UTC".to_owned()) })
    }

    /// A monotonic counter the host bumps whenever conversation history is erased
    /// or a companion is deleted, so background hooks like `on_compact` can
    /// discard stale writes instead of resurrecting erased data.
    ///
    /// Read it before the work, and again right before the write: a value that
    /// moved means everything the work was built on is gone.
    fn erase_generation(&self) -> u64 {
        0
    }

    /// The plugin's own data directory (`<state>/plugins-data/<id>/`), when
    /// the host gave the plugin one.
    fn data_dir(&self) -> Option<&Path>;
}

/// Where a plugin keeps the [`HostContext`] the host handed it, so every
/// handler can reach it and `shutdown` can let go of it.
///
/// A holder, not a lifecycle: the host still decides when a plugin starts and
/// stops, and [`HostSlot::get`] answers an error rather than a stale context
/// once it is cleared. The lock is the standard one, and a poisoned one answers
/// what it holds instead of panicking, so a failed handler never turns into a
/// dead plugin.
#[derive(Default)]
pub struct HostSlot {
    context: RwLock<Option<Arc<dyn HostContext>>>,
}

impl HostSlot {
    /// An empty slot: the plugin is not running.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps the context the host just handed over.
    pub fn set(&self, context: Arc<dyn HostContext>) {
        *write(&self.context) = Some(context);
    }

    /// Forgets the context, so later calls fail rather than reach a host that
    /// has stopped this plugin.
    pub fn clear(&self) {
        *write(&self.context) = None;
    }

    /// The context, or the error a call made while the plugin is not running
    /// answers with.
    pub fn get(&self) -> anyhow::Result<Arc<dyn HostContext>> {
        read(&self.context)
            .clone()
            .ok_or_else(|| anyhow::anyhow!("the plugin is not running"))
    }
}

impl std::fmt::Debug for HostSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSlot")
            .field("running", &read(&self.context).is_some())
            .finish()
    }
}

/// The value a `HostSlot` holds, read even from a poisoned lock: what was
/// written there is still what the host handed over, so the panic that poisoned
/// the lock is no reason to lose it.
fn read(
    lock: &RwLock<Option<Arc<dyn HostContext>>>,
) -> std::sync::RwLockReadGuard<'_, Option<Arc<dyn HostContext>>> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `HostSlot` lock taken for a change, recovered the same way.
fn write(
    lock: &RwLock<Option<Arc<dyn HostContext>>>,
) -> std::sync::RwLockWriteGuard<'_, Option<Arc<dyn HostContext>>> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The callbacks a work harness reaches while it runs one `WorkRun`: the tool
/// pipeline, its reports, its questions and its own state.
///
/// Only a harness is handed one, and only for the run it is working on, so an
/// ordinary plugin has no way to reach the tool pipeline.
pub trait WorkHost: Send + Sync {
    /// Runs one tool through the unified pipeline: hooks and approval
    /// included, whatever provides the tool.
    fn tool_call(
        &self,
        request: HostToolCallRequest,
    ) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>>;

    /// Searches the available tools by name and description (progressive
    /// disclosure).
    fn tool_search(
        &self,
        query: &str,
        limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<ToolSearchHit>>>;

    /// Loads the full definitions of the named tools.
    fn tool_load(&self, names: &[String]) -> BoxFuture<'_, anyhow::Result<Vec<ToolDef>>>;

    /// Reports a work run's progress; the head relays it in the companion's
    /// words.
    fn work_report(&self, report: WorkReportInput) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Asks the person a question on behalf of a work run and waits for the
    /// answer.
    fn work_ask(&self, ask: WorkAskInput) -> BoxFuture<'_, anyhow::Result<WorkAskOutput>>;

    /// Saves the checkpoint state a work run hands to the next run or a
    /// restart.
    fn work_save_state(&self, save: WorkSaveStateInput) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Ends a work run with its result.
    fn work_finish(&self, finish: WorkFinishInput) -> BoxFuture<'_, anyhow::Result<()>>;
}

/// The `Extension` contract: the hooks, tools and actions a plugin offers, one
/// typed method per hook.
///
/// Every method defaults to an `unsupported` error, never to an allowing or
/// empty success: a plugin that declares a `critical` hook and does not answer
/// it must fail closed.
pub trait Extension: Send + Sync {
    fn on_stimulus(
        &self,
        _input: OnStimulusInput,
    ) -> BoxFuture<'_, anyhow::Result<OnStimulusOutput>> {
        Box::pin(async { Err(unsupported("hook/on_stimulus")) })
    }

    fn before_turn(
        &self,
        _input: BeforeTurnInput,
    ) -> BoxFuture<'_, anyhow::Result<PromptContribution>> {
        Box::pin(async { Err(unsupported("hook/before_turn")) })
    }

    fn before_tool(
        &self,
        _input: BeforeToolInput,
    ) -> BoxFuture<'_, anyhow::Result<BeforeToolVerdict>> {
        Box::pin(async { Err(unsupported("hook/before_tool")) })
    }

    fn after_tool(&self, _input: AfterToolInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("hook/after_tool")) })
    }

    fn on_compact(&self, _input: OnCompactInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("hook/on_compact")) })
    }

    fn on_history_erased(&self, _input: OnHistoryErasedInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("hook/on_history_erased")) })
    }

    fn on_companion_deleted(
        &self,
        _input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("hook/on_companion_deleted")) })
    }

    /// Executes one of the plugin's own tools.
    fn call_tool(&self, _call: PluginToolCall) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
        Box::pin(async { Err(unsupported("tool/call")) })
    }

    /// Runs one `POST /v1/plugins/{id}/action` action.
    fn invoke_action(&self, _action: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        Box::pin(async { Err(unsupported("action/invoke")) })
    }
}

/// The `ModelProvider` contract: the four modalities, the models one
/// connection offers, and whether it answers at all.
///
/// A provider need not serve every modality, so the modality methods default
/// to `UnsupportedInput` instead of forcing an empty answer.
pub trait ModelProvider: Send + Sync {
    /// Lists the models one connection of this provider offers.
    fn list_models(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelInfo>, ProviderError>>;

    /// Runs one language call on one connection, streaming deltas to `sink`.
    ///
    /// The host resolves any image blob references to bytes before calling
    /// the provider; a provider whose model cannot read images answers
    /// `unsupported_input` rather than dropping them.
    fn language(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, Result<LanguageResponse, ProviderError>> {
        Box::pin(async { Err(not_served("language calls")) })
    }

    /// Runs one embedding call on one connection.
    fn embedding(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: EmbeddingRequest,
    ) -> BoxFuture<'_, Result<EmbeddingResponse, ProviderError>> {
        Box::pin(async { Err(not_served("embeddings")) })
    }

    /// Runs one speech-to-text call on one connection.
    fn stt(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: SttRequest,
    ) -> BoxFuture<'_, Result<SttResponse, ProviderError>> {
        Box::pin(async { Err(not_served("speech to text")) })
    }

    /// Runs one text-to-speech call on one connection.
    fn tts(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: TtsRequest,
    ) -> BoxFuture<'_, Result<TtsResponse, ProviderError>> {
        Box::pin(async { Err(not_served("speech synthesis")) })
    }

    /// Checks that one connection is reachable and what it offers.
    fn probe(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<ProviderProbeResult, ProviderError>>;
}

/// The `WorkHarness` contract: how one run of a `WorkRun` is carried out.
pub trait WorkHarness: Send + Sync {
    /// Starts one run of a declared work harness.
    fn start(
        &self,
        input: WorkStartInput,
        host: Arc<dyn WorkHost>,
    ) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Feeds an additional instruction into a running work run.
    fn input(&self, input: WorkInputRequest) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Cancels a running work run.
    fn cancel(&self, run_id: &WorkRunId) -> BoxFuture<'_, anyhow::Result<()>>;
}

/// The single Host plugin contract. Every built-in plugin is one Rust crate
/// that implements this directly, so the host wires it in one line and can
/// turn it off or replace it without touching another plugin.
///
/// Only [`HostPlugin::descriptor`] is required. The hooks, tools and actions
/// come from [`HostPlugin::extension`], a model provider from
/// [`HostPlugin::model_provider`] and a work harness from
/// [`HostPlugin::work_harness`], and the host only calls the ones the
/// descriptor declares.
pub trait HostPlugin: Send + Sync {
    /// The single declaration the host registers at startup.
    fn descriptor(&self) -> PluginDescriptor;

    /// What this plugin offers beyond starting and its provider or work
    /// methods, when it offers anything.
    fn extension(&self) -> Option<&dyn Extension> {
        None
    }

    /// The provider this plugin is, when its descriptor declares providers.
    fn model_provider(&self) -> Option<&dyn ModelProvider> {
        None
    }

    /// The work harness this plugin is, when its descriptor declares
    /// `work_harnesses`.
    fn work_harness(&self) -> Option<&dyn WorkHarness> {
        None
    }

    /// Called once when the plugin is enabled, with the host callback
    /// surface and the plugin's settings.
    fn initialize(
        &self,
        _context: Arc<dyn HostContext>,
        _settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Called when the plugin is disabled, updated or removed. The host
    /// waits for it before reclaiming the process.
    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// The error every defaulted capability method answers with.
fn unsupported(method: &str) -> anyhow::Error {
    anyhow::anyhow!("plugin does not support {method}")
}

/// The failure a provider answers with for a modality it does not serve.
fn not_served(name: &str) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::UnsupportedInput,
        format!("this provider does not serve {name}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::default_model_priority;
    use ene_domain::id::PluginId;
    use ene_domain::safety::{CallTarget, FrozenCall};
    use ene_domain::types::LocalizedText;
    use std::future::Future;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    /// Drives a future that is ready immediately (the default trait methods
    /// are) to completion without an async runtime.
    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    struct StubContext;

    impl HostContext for StubContext {
        fn storage_get(&self, _key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn storage_set(
            &self,
            _key: &str,
            _value: Value,
            _data_class: DataClass,
        ) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn storage_delete(&self, _key: &str) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn storage_compare_and_set(
            &self,
            _key: &str,
            _expected: Option<Value>,
            _new: Option<Value>,
            _data_class: DataClass,
        ) -> BoxFuture<'_, anyhow::Result<bool>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn storage_list(
            &self,
            _prefix: Option<&str>,
        ) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn model_language(
            &self,
            _request: LanguageRequest,
            _sink: Option<Arc<dyn LanguageDeltaSink>>,
        ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn model_embedding(
            &self,
            _request: EmbeddingRequest,
        ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn history_search(
            &self,
            _companion_id: &CompanionId,
            _query: &str,
            _limit: Option<u32>,
        ) -> BoxFuture<'_, anyhow::Result<Vec<HistorySearchHit>>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn emit_stimulus(&self, _stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn data_dir(&self) -> Option<&Path> {
            None
        }
    }

    struct MinimalPlugin;

    impl HostPlugin for MinimalPlugin {
        fn descriptor(&self) -> PluginDescriptor {
            PluginDescriptor::new(
                PluginId::from("ene.minimal"),
                LocalizedText::Plain("minimal".to_owned()),
                "1.0.0",
                LocalizedText::Plain("test plugin".to_owned()),
            )
        }
    }

    #[test]
    fn host_context_is_object_safe() {
        let context: Arc<dyn HostContext> = Arc::new(StubContext);
        assert!(context.data_dir().is_none());
        let result = block_on(context.storage_get("k"));
        assert!(result.is_err());
    }

    #[test]
    fn a_host_slot_answers_only_while_the_plugin_runs() -> anyhow::Result<()> {
        let slot = HostSlot::new();
        let Err(error) = slot.get() else {
            anyhow::bail!("a plugin that is not running has no host");
        };
        assert!(
            error.to_string().contains("not running"),
            "the error says the plugin is not running: {error}"
        );
        assert!(!format!("{slot:?}").contains("running: true"));

        slot.set(Arc::new(StubContext));
        let held = slot.get()?;
        assert!(
            block_on(held.storage_get("k")).is_err(),
            "the slot hands back the context the host gave it"
        );
        assert!(format!("{slot:?}").contains("running: true"));

        slot.clear();
        assert!(
            slot.get().is_err(),
            "a stopped plugin reaches no host instead of a stale one"
        );
        Ok(())
    }

    #[test]
    fn host_timezone_defaults_to_utc_and_include_shared_to_false() -> anyhow::Result<()> {
        let context: Arc<dyn HostContext> = Arc::new(StubContext);
        assert_eq!(block_on(context.host_timezone())?, "UTC");
        assert_eq!(
            context.erase_generation(),
            0,
            "a host that erases nothing answers `0`, so a plugin reads one number"
        );
        assert!(!IndexQuery::default().include_shared);
        let query: IndexQuery = serde_json::from_value(serde_json::json!({"limit": 5}))?;
        assert!(!query.include_shared);
        assert_eq!(query.companion_id, None);
        // A tool call that names no companion still deserializes.
        let call: PluginToolCall =
            serde_json::from_value(serde_json::json!({"name": "t", "arguments": null}))?;
        assert_eq!(call.companion_id, None);
        Ok(())
    }

    #[test]
    fn a_plugin_that_offers_nothing_answers_none_to_every_contract() {
        let plugin: &dyn HostPlugin = &MinimalPlugin;
        assert_eq!(plugin.descriptor().id.as_str(), "ene.minimal");
        assert!(
            plugin.extension().is_none(),
            "a plugin that offers no hooks, tools or actions says so"
        );
        assert!(
            plugin.model_provider().is_none(),
            "a plugin that serves no models says so"
        );
        assert!(
            plugin.work_harness().is_none(),
            "a plugin that runs no work says so"
        );

        let context: Arc<dyn HostContext> = Arc::new(StubContext);
        assert!(block_on(plugin.initialize(context, Map::new())).is_ok());
        assert!(block_on(plugin.shutdown()).is_ok());
    }

    #[test]
    fn a_modality_a_provider_does_not_serve_is_unsupported_input() {
        struct LabOnly;

        impl ModelProvider for LabOnly {
            fn list_models(
                &self,
                _connection: &ProviderConnectionConfig,
            ) -> BoxFuture<'_, Result<Vec<ProviderModelInfo>, ProviderError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn probe(
                &self,
                _connection: &ProviderConnectionConfig,
            ) -> BoxFuture<'_, Result<ProviderProbeResult, ProviderError>> {
                Box::pin(async {
                    Ok(ProviderProbeResult {
                        reachable: true,
                        detail: None,
                        models: Vec::new(),
                    })
                })
            }
        }

        let connection = ProviderConnectionConfig {
            connection_id: ene_domain::id::ConnectionId::from("test"),
            adapter: "lab".to_owned(),
            endpoint: None,
            api_key: None,
            settings: Map::new(),
        };
        let request = TtsRequest {
            model: "lab".to_owned(),
            text: "hi".to_owned(),
            voice_settings: Map::new(),
            priority: default_model_priority(),
        };
        let provider: &dyn ModelProvider = &LabOnly;
        let error = block_on(provider.tts(&connection, request))
            .expect_err("a provider without speech synthesis says so");
        assert_eq!(error.kind, ProviderErrorKind::UnsupportedInput);
    }

    #[test]
    fn every_extension_default_is_unsupported() {
        struct Bare;

        impl Extension for Bare {}

        let extension: &dyn Extension = &Bare;
        let call = || {
            FrozenCall::new(
                CallTarget::Core,
                "t".to_owned(),
                Value::Null,
                CallScope::DialogueTurn {
                    turn_id: ene_domain::id::TurnId::new_uuid(),
                },
            )
        };
        assert!(
            block_on(extension.before_tool(BeforeToolInput {
                call: call(),
                context: ene_domain::safety::ToolApprovalContext {
                    work_session_id: WorkSessionId::new_uuid(),
                    goal: String::new(),
                    origin: WorkOrigin::User,
                    recent_observation_text: None,
                    recent_blob_ids: Vec::new(),
                    recent_turns: Vec::new(),
                    answer: None,
                    tool: None,
                    work_folders: Vec::new(),
                },
            }))
            .is_err(),
            "a hook that is not implemented must fail closed, never allow"
        );
        assert!(
            block_on(extension.call_tool(PluginToolCall {
                name: "t".to_owned(),
                arguments: Value::Null,
                scope: None,
                companion_id: None,
                asked_by_person: false,
            }))
            .is_err()
        );
        assert!(block_on(extension.invoke_action("a", Value::Null)).is_err());
    }

    #[test]
    fn work_start_input_roundtrips() -> anyhow::Result<()> {
        let input = WorkStartInput {
            session_id: WorkSessionId::new_uuid(),
            run_id: WorkRunId::new_uuid(),
            companion_id: CompanionId::from("ene"),
            instruction: "fix the build".to_owned(),
            origin: WorkOrigin::User,
            model_slot: Some("work.standard".to_owned()),
            available_tools: Vec::new(),
            prompt_tail: None,
            saved_state: Some(serde_json::json!({"step": 2})),
        };
        let value = serde_json::to_value(&input)?;
        assert_eq!(value["origin"], serde_json::json!("user"));
        assert_eq!(value["model_slot"], serde_json::json!("work.standard"));
        assert_eq!(serde_json::from_value::<WorkStartInput>(value)?, input);
        Ok(())
    }

    #[test]
    fn work_dtos_roundtrip() -> anyhow::Result<()> {
        let report = WorkReportInput {
            run_id: WorkRunId::new_uuid(),
            text: "half way".to_owned(),
            details: None,
        };
        assert_eq!(
            serde_json::from_value::<WorkReportInput>(serde_json::to_value(&report)?)?,
            report
        );
        let ask = WorkAskInput {
            run_id: WorkRunId::new_uuid(),
            question: "which file?".to_owned(),
            choices: vec!["a".to_owned(), "b".to_owned()],
        };
        assert_eq!(
            serde_json::from_value::<WorkAskInput>(serde_json::to_value(&ask)?)?,
            ask
        );
        let answer = WorkAskOutput {
            answer: "a".to_owned(),
            choice_id: Some("0".to_owned()),
        };
        assert_eq!(
            serde_json::from_value::<WorkAskOutput>(serde_json::to_value(&answer)?)?,
            answer
        );
        let finish = WorkFinishInput {
            run_id: WorkRunId::new_uuid(),
            status: WorkFinishStatus::Completed,
            summary: "done".to_owned(),
            result: None,
        };
        let value = serde_json::to_value(&finish)?;
        assert_eq!(value["status"], serde_json::json!("completed"));
        assert_eq!(serde_json::from_value::<WorkFinishInput>(value)?, finish);
        Ok(())
    }

    #[test]
    fn delta_sink_receives_deltas() {
        struct Collector(std::sync::Mutex<Vec<LanguageDelta>>);
        impl LanguageDeltaSink for Collector {
            fn on_delta(&self, delta: LanguageDelta) {
                if let Ok(mut deltas) = self.0.lock() {
                    deltas.push(delta);
                }
            }
        }
        let collector = Collector(std::sync::Mutex::new(Vec::new()));
        collector.on_delta(LanguageDelta::Text {
            text: "hi".to_owned(),
        });
        let deltas = collector.0.lock().expect("lock holds");
        assert_eq!(deltas.len(), 1);
    }

    #[test]
    fn blobs_and_the_hybrid_index_default_to_unsupported() {
        let context: Arc<dyn HostContext> = Arc::new(StubContext);
        assert!(
            block_on(context.read_blob(&BlobId::new_uuid())).is_err(),
            "a host without blobs says so instead of answering empty bytes"
        );
        let document = IndexDocument {
            id: "memory-1".to_owned(),
            companion_id: Some(CompanionId::from("ene")),
            data_class: DataClass::Conversation,
            text: "remember the walk".to_owned(),
            metadata: serde_json::json!({"kind": "episode"}),
            embedding: None,
            embedding_space_id: None,
        };
        assert!(block_on(context.index_put(document)).is_err());
        assert!(block_on(context.index_get("memory-1")).is_err());
        assert!(block_on(context.index_delete("memory-1")).is_err());
        assert!(block_on(context.index_search(IndexQuery::default())).is_err());
    }

    #[test]
    fn index_document_and_query_roundtrip() -> anyhow::Result<()> {
        let document = IndexDocument {
            id: "memory-1".to_owned(),
            companion_id: Some(CompanionId::from("ene")),
            data_class: DataClass::Conversation,
            text: "散歩の話".to_owned(),
            metadata: serde_json::json!({"kind": "episode"}),
            embedding: Some(vec![0.1, 0.2]),
            embedding_space_id: Some("space-1".to_owned()),
        };
        let value = serde_json::to_value(&document)?;
        assert_eq!(value["data_class"], serde_json::json!("conversation"));
        assert_eq!(value["companion_id"], serde_json::json!("ene"));
        assert_eq!(
            serde_json::from_value::<IndexDocument>(value)?,
            document,
            "a document survives serde with its embedding and metadata"
        );

        let minimal: IndexDocument = serde_json::from_value(serde_json::json!({
            "id": "memory-2",
            "text": "bare"
        }))?;
        assert_eq!(minimal.data_class, DataClass::Conversation);
        assert_eq!(minimal.metadata, Value::Null);
        assert_eq!(minimal.companion_id, None);

        let query = IndexQuery {
            companion_id: Some(CompanionId::from("ene")),
            include_shared: false,
            text: Some("散歩".to_owned()),
            embedding: None,
            embedding_space_id: None,
            limit: 5,
            offset: 10,
        };
        let value = serde_json::to_value(&query)?;
        assert_eq!(value["limit"], serde_json::json!(5));
        assert_eq!(value["offset"], serde_json::json!(10));
        assert_eq!(value["include_shared"], serde_json::json!(false));
        assert!(value.get("embedding").is_none());
        assert_eq!(serde_json::from_value::<IndexQuery>(value)?, query);

        let hit = IndexHit {
            id: "memory-1".to_owned(),
            companion_id: None,
            text: "散歩の話".to_owned(),
            metadata: Value::Null,
            score: 0.75,
        };
        let value = serde_json::to_value(&hit)?;
        assert_eq!(value["score"], serde_json::json!(0.75));
        assert_eq!(serde_json::from_value::<IndexHit>(value)?, hit);
        Ok(())
    }

    #[test]
    fn a_blob_reads_as_its_bytes_and_media_type() -> anyhow::Result<()> {
        struct OneBlob;

        impl BlobReader for OneBlob {
            fn read_blob<'a>(
                &'a self,
                _blob_id: &'a BlobId,
            ) -> BoxFuture<'a, anyhow::Result<BlobData>> {
                Box::pin(async {
                    Ok(BlobData {
                        bytes: vec![1, 2, 3],
                        media_type: "image/png".to_owned(),
                    })
                })
            }
        }

        let reader: Arc<dyn BlobReader> = Arc::new(OneBlob);
        let blob = block_on(reader.read_blob(&BlobId::new_uuid()))?;
        assert_eq!(blob.bytes, vec![1, 2, 3]);
        assert_eq!(blob.media_type, "image/png");
        Ok(())
    }
}
