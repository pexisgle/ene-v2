//! The host side of the contract: [`HostPlugin`] is what every Rust plugin
//! implements, the [`PluginSession`] it starts is the hooks, tools, actions and
//! model connections it offers, and [`HostContext`] the callback surface the
//! host hands it.
//!
//! # One contract, in process or out of it
//!
//! Every trait here is a [`remoc::rtc::remote`] trait, so the very same
//! implementation serves a built-in plugin in the host's own process and an
//! external plugin executable over a dedicated IPC channel. In process the
//! [`PluginHandle::local`] handle uses remoc's *local use*: the client and the
//! server halves meet without a connection, so no byte is serialized and no
//! task multiplexer is involved. Once the handles travel over a
//! [`PluginHandle::connect_io`] connection the identical calls are encoded with
//! [`WireCodec`] instead, which is why the call graph is a deployment decision
//! rather than a design one.
//!
//! # A plugin is a factory
//!
//! A plugin declares itself once ([`HostPlugin::descriptor`]) and, every time
//! the person enables it or changes its settings, starts a [`PluginSession`]
//! ([`HostPlugin::start`]). The session is what answers: its [`Extension`] for
//! hooks, tools and actions, its [`ModelProvider`] for model connections, and
//! its optional [`SessionControl`] so the plugin can finish what it was writing
//! before the host lets go of it. Nothing else remembers whether the plugin is
//! running, which is why turning one off and on again cannot leave a stale
//! half behind.
//!
//! A plugin shares the host's single `rusqlite` store through [`HostContext`]
//! (namespaced KV and the Japanese hybrid search index) and speaks `rig-core`'s
//! native model types: no DTO round trip loses a type, a signature or an image,
//! and `cargo deny` keeps the kernel and the store out of the plugins.

use crate::descriptor::{DataClass, PluginDescriptor};
use crate::hooks::{
    AfterToolInput, BeforeToolInput, BeforeToolVerdict, BeforeTurnInput, OnCompactInput,
    OnCompanionDeletedInput, OnHistoryErasedInput, OnStimulusInput, OnStimulusOutput,
    PromptContribution, ToolCallOutput,
};
use crate::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo, SttMeta,
    SttResponse, TtsAudio, TtsRequest,
};
pub use crate::rpc::{
    ActionRpcError, BinaryReceiver, BinarySender, DeltaReceiver, DeltaSender, GenerationReceiver,
    GenerationSender, MAX_AUDIO_BYTES, ProviderRpcError, RpcError, WireCodec, recv_bytes,
    send_bytes,
};
use ene_domain::id::{BlobId, CompanionId};
use ene_domain::safety::{CallScope, Stimulus};
/// A binary channel pair, for a provider that streams audio out on its own
/// channel: the sender half carries the bytes and the receiver half travels
/// back in [`TtsAudio`] (or arrives as the recording of [`ModelProvider::stt`]).
/// Keeping the sender half open without sending is how a test holds a stream
/// open that never delivers.
pub use remoc::rch::bin::channel as binary_channel;
use remoc::rtc;
/// The client half of every remote contract here, for the call options a
/// caller sets on it (sequential calls, stop-on-error) and for [`Client::closed`].
pub use remoc::rtc::Client;
use remoc::rtc::ServerShared;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use bytes::Bytes;

mod handle;
mod revoked;

pub use handle::PluginHandle;

/// The boxed future a plugin hands the host for a callback the RPC layer cannot
/// express: [`BlobReader::read_blob`] and the [`crate::testing`] callbacks, which
/// both stay in process.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// One blob's bytes and media type, as they come out of the host's
/// `BlobStore`. The bytes belong to the host: a reader reads them, never
/// rewrites them.
///
/// [`Bytes`] rather than `Vec<u8>`: it encodes as one CBOR byte string, so a
/// multi-megabyte image crosses an IPC channel at its own size and without a
/// copy per clone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobData {
    pub bytes: Bytes,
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexHit {
    pub id: String,
    pub companion_id: Option<CompanionId>,
    pub text: String,
    pub metadata: Value,
    /// How well the document answered the query, higher first.
    pub score: f32,
}

/// One tool call the host asks a plugin to execute (`tool/call`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderProbeResult {
    pub reachable: bool,
    pub detail: Option<String>,
    /// The models the probe listed, when it got that far.
    pub models: Vec<ProviderModelInfo>,
}

/// The callbacks the host answers for a plugin: its own KV area, its own
/// hybrid index, model calls, stimuli and the host's settings.
///
/// The host implements this once, in process, and hands the plugin a
/// [`HostContext`] around the generated client. A method that mutates what the
/// person sees reaches the store with `#[no_cancel]`, so a plugin that drops the
/// future, or a connection that breaks mid-call, cannot leave half a write
/// behind.
#[rtc::remote(clone, debug, tracing)]
pub trait HostService: Send + Sync {
    /// Reads one key from the plugin's own KV area.
    async fn storage_get(&self, key: String) -> Result<Option<Value>, RpcError>;

    /// Writes one key of the plugin's own KV area. `data_class` decides
    /// whether a history erase removes the value.
    #[no_cancel]
    async fn storage_set(
        &self,
        key: String,
        value: Value,
        data_class: DataClass,
    ) -> Result<(), RpcError>;

    /// Deletes one key of the plugin's own KV area.
    #[no_cancel]
    async fn storage_delete(&self, key: String) -> Result<(), RpcError>;

    /// Writes one key of the plugin's own KV area only when it still holds
    /// `expected`, and answers whether it applied.
    ///
    /// `expected: None` means the key is absent, and `new: None` deletes the
    /// key: one transaction, so two writers that compare against the same value
    /// cannot both win. This is the only way a plugin updates a value it read
    /// earlier without losing another writer's change.
    #[no_cancel]
    async fn storage_compare_and_set(
        &self,
        key: String,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> Result<bool, RpcError>;

    /// Lists the plugin's own keys, optionally only under `prefix`.
    async fn storage_list(&self, prefix: Option<String>) -> Result<Vec<String>, RpcError>;

    /// Calls a language model through a declared `model_slots` slot (or the
    /// host's shared `decision` slot). Streamed deltas go to `delta_tx` when
    /// one is given.
    async fn model_language(
        &self,
        request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, RpcError>;

    /// Calls an embedding model through a declared slot.
    async fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> Result<EmbeddingResponse, RpcError>;

    /// Emits a stimulus into the attention layer. Only for plugins that
    /// declared `stimulus_sources: true`.
    async fn emit_stimulus(&self, stimulus: Stimulus) -> Result<(), RpcError>;

    /// Writes one document into the plugin's own hybrid search index.
    #[no_cancel]
    async fn index_put(&self, document: IndexDocument) -> Result<(), RpcError>;

    /// Reads one document of the plugin's own index by id.
    async fn index_get(&self, id: String) -> Result<Option<IndexDocument>, RpcError>;

    /// Deletes one document of the plugin's own index by id.
    #[no_cancel]
    async fn index_delete(&self, id: String) -> Result<(), RpcError>;

    /// Searches the plugin's own index, full-text, vector, or both.
    async fn index_search(&self, query: IndexQuery) -> Result<Vec<IndexHit>, RpcError>;

    /// The host's configured IANA timezone (e.g. `Asia/Tokyo`, or `UTC`).
    async fn host_timezone(&self) -> Result<String, RpcError>;
}

/// The callback surface the host hands every plugin session, and the only way a
/// plugin reaches the host's store, index and models.
///
/// It travels as one value over [`PluginFactory::start`]: the service client,
/// the plugin's own data directory, and the [`GenerationReceiver`] that pushes
/// the erase generation. Every method is an ordinary cancellable call; a plugin
/// must not assume one completes after the host stopped it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostContext {
    /// The client half of the host's [`HostService`].
    service: HostServiceClient<WireCodec>,
    /// The plugin's own data directory (`<state>/plugins-data/<id>/`), when the
    /// host gave the plugin one.
    data_dir: Option<PathBuf>,
    /// The erase generation, pushed by the host whenever conversation history
    /// is erased or a companion is deleted.
    erase_generation: GenerationReceiver,
}

impl HostContext {
    /// A context around a hand-made service client, as
    /// [`HostContext::serve`] returns one.
    pub fn new(
        service: HostServiceClient<WireCodec>,
        data_dir: Option<PathBuf>,
        erase_generation: GenerationReceiver,
    ) -> Self {
        Self {
            service,
            data_dir,
            erase_generation,
        }
    }

    /// Serves `service` in this process and answers the context a plugin gets
    /// from it.
    ///
    /// This is remoc's local use: the client and the server meet without a
    /// connection or a codec, so a built-in plugin reaches the host's store as
    /// directly as a function call. Dropping the [`HostContextServerHandle`]
    /// revokes the surface: a call started afterwards fails at once, while one
    /// already inside a `#[no_cancel]` method finishes, and the serving task
    /// ends by itself once the plugin drops its [`HostContext`].
    pub fn serve<S: HostService + 'static>(
        service: Arc<S>,
        data_dir: Option<PathBuf>,
        erase_generation: GenerationReceiver,
    ) -> (Self, HostContextServerHandle) {
        let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = Arc::new(revoked::Revocable::new(service, Arc::clone(&revoked)));
        let (server, client) =
            HostServiceServerShared::<revoked::Revocable<S>, WireCodec>::new(gate);
        drop(tokio::spawn(async move {
            if let Err(error) = server.serve().await {
                tracing::debug!(%error, "the host service rpc server stopped");
            }
        }));
        (
            Self::new(client, data_dir, erase_generation),
            HostContextServerHandle { revoked },
        )
    }

    /// Reads one key from the plugin's own KV area.
    pub async fn storage_get(&self, key: &str) -> anyhow::Result<Option<Value>> {
        self.service
            .storage_get(key.to_owned())
            .await
            .map_err(anyhow::Error::new)
    }

    /// Writes one key of the plugin's own KV area.
    pub async fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> anyhow::Result<()> {
        self.service
            .storage_set(key.to_owned(), value, data_class)
            .await
            .map_err(anyhow::Error::new)
    }

    /// Deletes one key of the plugin's own KV area.
    pub async fn storage_delete(&self, key: &str) -> anyhow::Result<()> {
        self.service
            .storage_delete(key.to_owned())
            .await
            .map_err(anyhow::Error::new)
    }

    /// Writes one key only when it still holds `expected`, and answers whether
    /// it applied.
    pub async fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> anyhow::Result<bool> {
        self.service
            .storage_compare_and_set(key.to_owned(), expected, new, data_class)
            .await
            .map_err(anyhow::Error::new)
    }

    /// Lists the plugin's own keys, optionally only under `prefix`.
    pub async fn storage_list(&self, prefix: Option<&str>) -> anyhow::Result<Vec<String>> {
        self.service
            .storage_list(prefix.map(str::to_owned))
            .await
            .map_err(anyhow::Error::new)
    }

    /// Calls a language model, streaming its deltas into `delta_tx` when one is
    /// given.
    pub async fn model_language(
        &self,
        request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> anyhow::Result<LanguageResponse> {
        self.service
            .model_language(request, delta_tx)
            .await
            .map_err(anyhow::Error::new)
    }

    /// Calls an embedding model.
    pub async fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> anyhow::Result<EmbeddingResponse> {
        self.service
            .model_embedding(request)
            .await
            .map_err(anyhow::Error::new)
    }

    /// Emits a stimulus into the attention layer.
    pub async fn emit_stimulus(&self, stimulus: Stimulus) -> anyhow::Result<()> {
        self.service
            .emit_stimulus(stimulus)
            .await
            .map_err(anyhow::Error::new)
    }

    /// Writes one document into the plugin's own index.
    pub async fn index_put(&self, document: IndexDocument) -> anyhow::Result<()> {
        self.service
            .index_put(document)
            .await
            .map_err(anyhow::Error::new)
    }

    /// Reads one document of the plugin's own index by id.
    pub async fn index_get(&self, id: &str) -> anyhow::Result<Option<IndexDocument>> {
        self.service
            .index_get(id.to_owned())
            .await
            .map_err(anyhow::Error::new)
    }

    /// Deletes one document of the plugin's own index by id.
    pub async fn index_delete(&self, id: &str) -> anyhow::Result<()> {
        self.service
            .index_delete(id.to_owned())
            .await
            .map_err(anyhow::Error::new)
    }

    /// Searches the plugin's own index, full-text, vector, or both.
    pub async fn index_search(&self, query: IndexQuery) -> anyhow::Result<Vec<IndexHit>> {
        self.service
            .index_search(query)
            .await
            .map_err(anyhow::Error::new)
    }

    /// The host's configured IANA timezone.
    pub async fn host_timezone(&self) -> anyhow::Result<String> {
        self.service
            .host_timezone()
            .await
            .map_err(anyhow::Error::new)
    }

    /// A monotonic counter the host moves on whenever conversation history is
    /// erased or a companion is deleted, so background hooks like `on_compact`
    /// can discard stale writes instead of resurrecting erased data.
    ///
    /// Read it before the work, and again right before the write: a value that
    /// moved means everything the work was built on is gone. The host pushes it
    /// over a watch channel, so this read is a local borrow of the newest value
    /// rather than a round trip.
    ///
    /// It answers an error, never `0`, once the host that pushed the generation
    /// is gone: a plugin that reads a made-up generation would file its work as
    /// current and write back what the person erased.
    pub fn erase_generation(&self) -> anyhow::Result<u64> {
        // `borrow()` alone keeps answering the last value after the sender is
        // gone, so the clone first marks the current value seen and then asks
        // `has_changed()`: a dropped or broken sender answers `Err` there,
        // while a live one answers `Ok` and the borrow reads the newest value.
        let mut watch = self.erase_generation.clone();
        watch.mark_unchanged();
        if watch.has_changed().is_err() {
            return Err(anyhow::anyhow!(
                "the host closed the erase generation it was pushing"
            ));
        }
        watch
            .borrow()
            .map(|generation| *generation)
            .map_err(|_| anyhow::anyhow!("the host closed the erase generation it was pushing"))
    }

    /// The watch receiver behind [`HostContext::erase_generation`], so a hook
    /// that must react to an erase — `on_compact` waiting for the generation to
    /// move before it writes — awaits `changed()` instead of polling.
    pub fn erase_watch(&self) -> GenerationReceiver {
        self.erase_generation.clone()
    }

    /// The plugin's own data directory, when the host gave the plugin one.
    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }
}

/// The serving task behind a [`HostContext`], revoked when it is dropped.
///
/// Dropping this never cuts a call in progress: it closes the surface for new
/// calls, and the serving task ends by itself once the plugin lets go of the
/// [`HostContext`] that reaches it.
#[derive(Debug)]
pub struct HostContextServerHandle {
    revoked: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for HostContextServerHandle {
    fn drop(&mut self) {
        self.revoked
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Starting a plugin session: the one call the host makes to get the hooks,
/// tools, actions and model connections a plugin offers.
#[rtc::remote(clone, debug, tracing)]
pub trait PluginFactory: Send + Sync {
    /// Starts one session with the host callback surface and the plugin's
    /// settings, and answers what it offers.
    ///
    /// A session the plugin cannot start is an error, never an empty success:
    /// the host reports the plugin as down instead of calling capabilities it
    /// never received.
    async fn start(
        &self,
        context: HostContext,
        settings: Map<String, Value>,
    ) -> Result<PluginSession, RpcError>;
}

/// What a plugin's session offers the host can let go of it: the optional
/// counterpart of [`PluginFactory::start`].
///
/// The host calls it before it reclaims the session, so a plugin finishes what
/// it was writing instead of losing it, and waits for it, so the plugin's own
/// work is done before its process goes away. `#[no_cancel]` because a shutdown
/// that is cut in half is the very thing it exists to prevent.
#[rtc::remote(clone, debug, tracing)]
pub trait SessionControl: Send + Sync {
    /// Called when the session is stopped, updated or replaced.
    #[no_cancel]
    async fn shutdown(&self) -> Result<(), RpcError> {
        Ok(())
    }
}

/// One started session: the capabilities a plugin offers this time, each as the
/// client the host calls it through.
///
/// A plugin never builds this by hand. It builds [`SessionExports`] out of the
/// objects it just made, and the conversion spawns one server per capability.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginSession {
    /// How the host lets the session finish, when the plugin answers it.
    pub control: Option<SessionControlClient<WireCodec>>,
    /// The hooks, tools and actions of this session.
    pub extension: Option<ExtensionClient<WireCodec>>,
    /// The model connections this session serves.
    pub model_provider: Option<ModelProviderClient<WireCodec>>,
}

impl PluginSession {
    /// Whether this session offers hooks, tools or actions.
    pub fn has_extension(&self) -> bool {
        self.extension.is_some()
    }

    /// Whether this session serves model connections.
    pub fn has_model_provider(&self) -> bool {
        self.model_provider.is_some()
    }
}

/// What one session exports: the plugin objects that answer it, and the servers
/// that carry their calls.
///
/// A plugin writes [`SessionExports::new`] and adds the capabilities it actually
/// implements. Converting it into a [`PluginSession`] spawns each server, and
/// each ends by itself once the host drops its client, so nothing here needs a
/// forced abort to stop.
#[derive(Default)]
pub struct SessionExports {
    control: Option<SessionControlClient<WireCodec>>,
    extension: Option<ExtensionClient<WireCodec>>,
    model_provider: Option<ModelProviderClient<WireCodec>>,
    /// The serving futures, run concurrently until their clients drop.
    servers: Vec<BoxFuture<'static, ()>>,
}

impl SessionExports {
    /// A session that offers nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the hooks, tools and actions `plugin` offers.
    pub fn with_extension<E: Extension + 'static>(mut self, plugin: Arc<E>) -> Self {
        let (server, extension) = ExtensionServerShared::<E, WireCodec>::new(plugin);
        self.servers.push(serving(server.serve(), "extension"));
        self.extension = Some(extension);
        self
    }

    /// Adds the model connections `plugin` serves.
    pub fn with_model_provider<P: ModelProvider + 'static>(mut self, plugin: Arc<P>) -> Self {
        let (server, model_provider) = ModelProviderServerShared::<P, WireCodec>::new(plugin);
        self.servers.push(serving(server.serve(), "model provider"));
        self.model_provider = Some(model_provider);
        self
    }

    /// Adds the call that lets `plugin` finish before the host lets go of it.
    pub fn with_shutdown<C: SessionControl + 'static>(mut self, plugin: Arc<C>) -> Self {
        let (server, control) = SessionControlServerShared::<C, WireCodec>::new(plugin);
        self.servers
            .push(serving(server.serve(), "session control"));
        self.control = Some(control);
        self
    }

    /// [`SessionExports::with_extension`], named for what it adds.
    pub fn extension<E: Extension + 'static>(self, plugin: Arc<E>) -> Self {
        self.with_extension(plugin)
    }

    /// [`SessionExports::with_model_provider`], named for what it adds.
    pub fn model_provider<P: ModelProvider + 'static>(self, plugin: Arc<P>) -> Self {
        self.with_model_provider(plugin)
    }

    /// [`SessionExports::with_shutdown`], named for what it adds.
    pub fn shutdown<C: SessionControl + 'static>(self, plugin: Arc<C>) -> Self {
        self.with_shutdown(plugin)
    }
}

impl From<SessionExports> for PluginSession {
    /// Spawns the server of each capability. None of them is aborted: each ends
    /// by itself once the host drops its client, which is what lets a
    /// `#[no_cancel]` call already in flight finish.
    fn from(exports: SessionExports) -> Self {
        let SessionExports {
            control,
            extension,
            model_provider,
            servers,
        } = exports;
        for server in servers {
            drop(tokio::spawn(server));
        }
        Self {
            control,
            extension,
            model_provider,
        }
    }
}

impl std::fmt::Debug for SessionExports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionExports")
            .field("control", &self.control.is_some())
            .field("extension", &self.extension.is_some())
            .field("model_provider", &self.model_provider.is_some())
            .finish_non_exhaustive()
    }
}

/// One capability's serving future, with its failure kept in the log instead of
/// the caller's way.
fn serving<F>(server: F, what: &'static str) -> BoxFuture<'static, ()>
where
    F: std::future::Future<Output = Result<(), remoc::rtc::ServeError>> + Send + 'static,
{
    Box::pin(async move {
        if let Err(error) = server.await {
            tracing::debug!(%error, "the plugin {what} rpc server stopped");
        }
    })
}

/// The `Extension` contract: the hooks, tools and actions a plugin offers, one
/// typed method per hook.
///
/// Every method defaults to an error, never to an allowing or empty success: a
/// plugin that declares a `critical` hook and does not answer it must fail
/// closed.
#[rtc::remote(clone, debug, tracing)]
pub trait Extension: Send + Sync {
    /// Answers what to do with a stimulus before it reaches a companion.
    async fn on_stimulus(&self, _input: OnStimulusInput) -> Result<OnStimulusOutput, RpcError> {
        Err(RpcError::Remote(not_answered("hook/on_stimulus")))
    }

    /// Contributes to a prompt that is being built.
    async fn before_turn(&self, _input: BeforeTurnInput) -> Result<PromptContribution, RpcError> {
        Err(RpcError::Remote(not_answered("hook/before_turn")))
    }

    /// Answers the verdict of a tool call that is about to run.
    async fn before_tool(&self, _input: BeforeToolInput) -> Result<BeforeToolVerdict, RpcError> {
        Err(RpcError::Remote(not_answered("hook/before_tool")))
    }

    /// Notified of a tool call that ended, whatever its outcome.
    #[no_cancel]
    async fn after_tool(&self, _input: AfterToolInput) -> Result<(), RpcError> {
        Err(RpcError::Remote(not_answered("hook/after_tool")))
    }

    /// Compacts a message range in parallel with the core summary.
    async fn on_compact(&self, _input: OnCompactInput) -> Result<(), RpcError> {
        Err(RpcError::Remote(not_answered("hook/on_compact")))
    }

    /// Drops everything the plugin derived from the erased history.
    #[no_cancel]
    async fn on_history_erased(&self, _input: OnHistoryErasedInput) -> Result<(), RpcError> {
        Err(RpcError::Remote(not_answered("hook/on_history_erased")))
    }

    /// Drops everything the plugin holds about a deleted companion.
    #[no_cancel]
    async fn on_companion_deleted(&self, _input: OnCompanionDeletedInput) -> Result<(), RpcError> {
        Err(RpcError::Remote(not_answered("hook/on_companion_deleted")))
    }

    /// Executes one of the plugin's own tools.
    async fn call_tool(&self, _call: PluginToolCall) -> Result<ToolCallOutput, RpcError> {
        Err(RpcError::Remote(not_answered("tool/call")))
    }

    /// Runs one `POST /v1/plugins/{id}/action` action.
    ///
    /// The answer error keeps its kind, so the HTTP layer still answers 400,
    /// 404 or 409 for the failure the plugin reported.
    async fn invoke_action(
        &self,
        _action: String,
        _params: Value,
    ) -> Result<Value, ActionRpcError> {
        Err(ActionRpcError::Remote(not_answered("action/invoke")))
    }
}

/// The `ModelProvider` contract: the four modalities, the models one
/// connection offers, and whether it answers at all.
///
/// Listing and probing are required, because a provider that cannot say what it
/// offers cannot be assigned a slot. A provider need not serve every modality,
/// so the modality methods default to `UnsupportedInput` instead of forcing an
/// empty answer.
#[rtc::remote(clone, debug, tracing)]
pub trait ModelProvider: Send + Sync {
    /// Lists the models one connection of this provider offers.
    async fn list_models(
        &self,
        connection: ProviderConnectionConfig,
    ) -> Result<Vec<ProviderModelInfo>, ProviderRpcError>;

    /// Checks that one connection is reachable and what it offers.
    async fn probe(
        &self,
        connection: ProviderConnectionConfig,
    ) -> Result<ProviderProbeResult, ProviderRpcError>;

    /// Runs one language call on one connection, streaming deltas to `delta_tx`.
    ///
    /// The host resolves any image blob references to bytes before calling
    /// the provider; a provider whose model cannot read images answers
    /// `unsupported_input` rather than dropping them.
    async fn language(
        &self,
        _connection: ProviderConnectionConfig,
        _request: LanguageRequest,
        _delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, ProviderRpcError> {
        Err(ProviderRpcError::from(not_served("language calls")))
    }

    /// Runs one embedding call on one connection.
    async fn embedding(
        &self,
        _connection: ProviderConnectionConfig,
        _request: EmbeddingRequest,
    ) -> Result<EmbeddingResponse, ProviderRpcError> {
        Err(ProviderRpcError::from(not_served("embeddings")))
    }

    /// Runs one speech-to-text call on one connection.
    ///
    /// The PCM arrives as a [`BinaryReceiver`] rather than inside the request:
    /// a minute of 16 kHz audio is a few megabytes, and `remoc`'s byte channel
    /// carries it in chunks instead of as one item with a 16 MiB ceiling. Read
    /// it with [`recv_bytes`] and the audio's own ceiling.
    async fn stt(
        &self,
        _connection: ProviderConnectionConfig,
        _meta: SttMeta,
        _pcm_s16le: BinaryReceiver,
    ) -> Result<SttResponse, ProviderRpcError> {
        Err(ProviderRpcError::from(not_served("speech to text")))
    }

    /// Runs one text-to-speech call on one connection.
    ///
    /// The audio answers as a [`TtsAudio`] holding a [`BinaryReceiver`] for the
    /// same reason: the host reads it with
    /// [`TtsAudio::into_response`](crate::model::TtsAudio::into_response) and
    /// its own ceiling.
    async fn tts(
        &self,
        _connection: ProviderConnectionConfig,
        _request: TtsRequest,
    ) -> Result<TtsAudio, ProviderRpcError> {
        Err(ProviderRpcError::from(not_served("speech synthesis")))
    }
}

/// The single Host plugin contract. Every plugin is one Rust crate that
/// implements this and the capabilities its descriptor declares.
///
/// The host wires a plugin in one line ([`PluginHandle::local`]) or over a
/// connection ([`PluginHandle::connect_io`]), and can turn it off or replace it
/// without touching another plugin.
pub trait HostPlugin: Send + Sync + 'static {
    /// The declaration this plugin makes once, before it is started.
    fn descriptor(&self) -> PluginDescriptor;

    /// Starts one session: the hooks, tools, actions and model connections this
    /// plugin offers with these settings, around the host callback surface it
    /// was handed.
    ///
    /// Called when the person enables the plugin, and again with the new
    /// settings whenever they change them. The session owns the
    /// [`HostContext`]: nothing else holds it, so a session that ends takes its
    /// reach into the host with it.
    fn start(
        &self,
        context: HostContext,
        settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send;
}

/// The bridge that serves a [`HostPlugin`] as the remote [`PluginFactory`].
///
/// A plugin only writes [`HostPlugin::start`]; this turns it into the factory
/// server the other side calls and converts the [`SessionExports`] it answers
/// with into the [`PluginSession`] that travels back.
pub(crate) struct LocalFactory<P> {
    plugin: Arc<P>,
}

impl<P> LocalFactory<P> {
    pub(crate) fn new(plugin: Arc<P>) -> Self {
        Self { plugin }
    }
}

impl<P: HostPlugin> PluginFactory for LocalFactory<P> {
    async fn start(
        &self,
        context: HostContext,
        settings: Map<String, Value>,
    ) -> Result<PluginSession, RpcError> {
        Ok(self.plugin.start(context, settings).await?.into())
    }
}

/// The error a defaulted capability method answers with.
fn not_answered(method: &str) -> String {
    format!("plugin does not support {method}")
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
    use crate::rpc::generation_channel;
    use crate::testing::FakeHost;
    use ene_domain::id::{TurnId, WorkSessionId};
    use ene_domain::safety::{CallTarget, FrozenCall, ToolApprovalContext};
    use ene_domain::types::WorkOrigin;

    #[tokio::test]
    async fn an_extension_that_does_not_answer_before_tool_fails_closed() {
        struct Bare;

        impl Extension for Bare {}

        let extension = Bare;
        let input = BeforeToolInput {
            call: FrozenCall::new(
                CallTarget::Core,
                "t".to_owned(),
                Value::Null,
                CallScope::DialogueTurn {
                    turn_id: TurnId::new_uuid(),
                },
            ),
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
            extension.before_tool(input).await.is_err(),
            "a hook that is not implemented must fail closed, never allow"
        );
    }

    /// A dropped handle closes the surface for new calls, so a plugin that was
    /// turned off cannot write through a context the host forgot.
    #[tokio::test]
    async fn a_revoked_host_context_refuses_new_calls() -> anyhow::Result<()> {
        let host = Arc::new(FakeHost::new());
        let (context, handle) = HostContext::serve(host, None, generation_channel(0).1);
        assert!(
            context.storage_get("k").await?.is_none(),
            "the granted context reaches its host"
        );

        drop(handle);
        let error = context
            .storage_get("k")
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("a revoked context must refuse a call"))?;
        assert!(
            error.to_string().contains("host context closed"),
            "the error says the surface was revoked: {error}"
        );
        Ok(())
    }

    /// A dropped generation sender reads as an error, never as the stale last
    /// value: a plugin that read a made-up generation would file its work as
    /// current and write back what the person erased.
    #[tokio::test]
    async fn a_dropped_generation_sender_reads_as_an_error() -> anyhow::Result<()> {
        let host = Arc::new(FakeHost::new());
        let (sender, receiver) = generation_channel(7);
        let (context, _handle) = HostContext::serve(host, None, receiver);
        assert_eq!(
            context.erase_generation()?,
            7,
            "a live sender reads the generation it pushes"
        );

        drop(sender);
        let error = context.erase_generation().err().ok_or_else(|| {
            anyhow::anyhow!("a dropped sender must not read as a stale generation")
        })?;
        assert!(
            error.to_string().contains("erase generation"),
            "the error names the closed generation channel: {error}"
        );
        Ok(())
    }
}
