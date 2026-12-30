//! The host side of the contract: [`HostPlugin`] is what every built-in
//! Rust plugin (`plugins/builtin/ene-plugin-*`) implements, [`Extension`] is the hooks,
//! tools and actions it offers, [`ModelProvider`] its model connections, and
//! [`HostContext`] the callback surface the host hands a plugin.
//!
//! Everything runs in the host's own process, so a plugin shares the host's
//! single `rusqlite` store through [`HostContext`] (namespaced KV and the
//! Japanese hybrid search index) and speaks `rig-core`'s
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
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo, SttRequest,
    SttResponse, TtsRequest, TtsResponse,
};
use ene_domain::id::{BlobId, CompanionId};
use ene_domain::safety::{CallScope, Stimulus};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::{Arc, RwLock};

/// The boxed future every async method of this crate returns.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// One blob's bytes and media type, as they come out of the host's
/// `BlobStore`. The bytes belong to the host: a reader reads them, never
/// rewrites them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobData {
    pub bytes: Vec<u8>,
    pub media_type: String,
}

/// The host's read handle on its `BlobStore`, so the model router that needs
/// an image's bytes asks for them by [`BlobId`] instead of being handed every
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
#[derive(Clone, Debug, PartialEq)]
pub struct IndexDocument {
    pub id: String,
    pub companion_id: Option<CompanionId>,
    pub data_class: DataClass,
    /// The searchable text: Japanese unigram and bigram FTS5 reads it, so a
    /// one-character query still hits.
    pub text: String,
    pub metadata: Value,
    /// The embedding of `text`, when the plugin embedded it.
    pub embedding: Option<Vec<f32>>,
    /// The vector space `embedding` lives in: vectors of another space are
    /// never compared.
    pub embedding_space_id: Option<String>,
}

/// One hybrid search over a plugin's own index: full-text, vector, or both,
/// the two scores merged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexQuery {
    /// Only this companion's documents, plus the shared ones when
    /// `include_shared` is set; `None` applies no companion filter.
    pub companion_id: Option<CompanionId>,
    /// Also read the shared (`companion_id: None`) documents alongside the
    /// companion's own, never another companion's private ones.
    pub include_shared: bool,
    pub text: Option<String>,
    pub embedding: Option<Vec<f32>>,
    pub embedding_space_id: Option<String>,
    /// The most hits to return.
    pub limit: usize,
    /// How many documents of a plain listing to skip. It is honoured when the
    /// query has neither text nor embedding, so a page that reads the same
    /// unchanged documents again never repeats or skips one.
    pub offset: u32,
}

/// One hit of [`HostContext::index_search`].
#[derive(Clone, Debug, PartialEq)]
pub struct IndexHit {
    pub id: String,
    pub companion_id: Option<CompanionId>,
    pub text: String,
    pub metadata: Value,
    /// How well the document answered the query, higher first.
    pub score: f32,
}

/// One tool call the host asks a plugin to execute (`tool/call`).
#[derive(Clone, Debug, PartialEq)]
pub struct PluginToolCall {
    pub name: String,
    pub arguments: Value,
    /// The run or turn the call belongs to.
    pub scope: Option<CallScope>,
    /// The calling companion, when the kernel knows it from its context; a
    /// `head_pinned` tool reads it to act for the right companion.
    pub companion_id: Option<CompanionId>,
    /// Whether the turn that made the call answers the person's own words, as
    /// opposed to something a stimulus woke the companion for.
    pub asked_by_person: bool,
}

/// What a `provider/probe` call found out about a connection.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderProbeResult {
    pub reachable: bool,
    pub detail: Option<String>,
    /// The models the probe listed, when it got that far.
    pub models: Vec<ProviderModelInfo>,
}

/// The sink a streaming language call pushes deltas into. Deliberately a
/// cheap synchronous callback: a streaming provider must not allocate a
/// future per token.
pub trait LanguageDeltaSink: Send + Sync {
    /// Called for every streamed delta, in order.
    fn on_text(&self, text: &str);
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

    /// Emits a stimulus into the attention layer. Only for plugins that
    /// declared `stimulus_sources: true`.
    fn emit_stimulus(&self, stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Writes one document into the plugin's own hybrid search index.
    fn index_put<'a>(&'a self, document: IndexDocument) -> BoxFuture<'a, anyhow::Result<()>>;

    /// Reads one document of the plugin's own index by id.
    fn index_get<'a>(&'a self, id: &'a str)
    -> BoxFuture<'a, anyhow::Result<Option<IndexDocument>>>;

    /// Deletes one document of the plugin's own index by id.
    fn index_delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, anyhow::Result<()>>;

    /// Searches the plugin's own index, full-text, vector, or both.
    fn index_search<'a>(
        &'a self,
        query: IndexQuery,
    ) -> BoxFuture<'a, anyhow::Result<Vec<IndexHit>>>;

    /// The host's configured IANA timezone (e.g. `Asia/Tokyo`, or `UTC`).
    fn host_timezone(&self) -> BoxFuture<'_, anyhow::Result<String>>;

    /// A monotonic counter the host bumps whenever conversation history is erased
    /// or a companion is deleted, so background hooks like `on_compact` can
    /// discard stale writes instead of resurrecting erased data.
    ///
    /// Read it before the work, and again right before the write: a value that
    /// moved means everything the work was built on is gone.
    fn erase_generation(&self) -> u64;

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

/// The single Host plugin contract. Every built-in plugin is one Rust crate
/// that implements this directly, so the host wires it in one line and can
/// turn it off or replace it without touching another plugin.
///
/// Only [`HostPlugin::descriptor`] is required. The hooks, tools and actions
/// come from [`HostPlugin::extension`], a model provider from
/// [`HostPlugin::model_provider`], and the host only calls the ones the
/// descriptor declares.
pub trait HostPlugin: Send + Sync {
    /// The single declaration the host registers at startup.
    fn descriptor(&self) -> PluginDescriptor;

    /// What this plugin offers beyond starting and its provider method, when
    /// it offers anything.
    fn extension(&self) -> Option<&dyn Extension> {
        None
    }

    /// The provider this plugin is, when its descriptor declares providers.
    fn model_provider(&self) -> Option<&dyn ModelProvider> {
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
    use ene_domain::id::WorkSessionId;
    use ene_domain::safety::{CallTarget, FrozenCall, ToolApprovalContext};
    use ene_domain::types::WorkOrigin;
    use std::future::Future;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    /// Drives a future that is ready immediately to completion, without an
    /// async runtime.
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

        slot.set(Arc::new(crate::testing::FakeHost::new()));
        assert!(slot.get().is_ok(), "a running plugin reaches its host");
        assert!(format!("{slot:?}").contains("running: true"));

        slot.clear();
        assert!(
            slot.get().is_err(),
            "a stopped plugin reaches no host instead of a stale one"
        );
        Ok(())
    }

    #[test]
    fn an_extension_that_does_not_answer_before_tool_fails_closed() {
        struct Bare;

        impl Extension for Bare {}

        let extension: &dyn Extension = &Bare;
        let call = FrozenCall::new(
            CallTarget::Core,
            "t".to_owned(),
            Value::Null,
            CallScope::DialogueTurn {
                turn_id: ene_domain::id::TurnId::new_uuid(),
            },
        );
        let input = BeforeToolInput {
            call,
            context: ToolApprovalContext {
                work_session_id: WorkSessionId::new_uuid(),
                goal: String::new(),
                origin: WorkOrigin::User,
                recent_observation_text: None,
                recent_turns: Vec::new(),
                answer: None,
                tool: None,
                work_folders: Vec::new(),
            },
        };
        assert!(
            block_on(extension.before_tool(input)).is_err(),
            "a hook that is not implemented must fail closed, never allow"
        );
    }
}
