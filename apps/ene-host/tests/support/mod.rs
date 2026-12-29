#![forbid(unsafe_code)]
#![allow(dead_code, unreachable_pub)]

//! The harness the end-to-end tests share: a real bound `ene-host`, a real
//! OpenAI-compatible mock server for the provider plugin to call, and a raw
//! WebSocket client for the frames the SDK deliberately never sends.
//!
//! Nothing here is mocked on the host side: the tests talk to a listening
//! socket through `ene-client-sdk` and read what the real store, kernel and
//! provider plugin did.

use anyhow::{Context as _, bail, ensure};
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use ene_client_sdk::HostHttpClient;
use ene_client_sdk::control::ControlConfig;
use ene_domain::id::{BlobId, ClientId, PluginId};
use ene_domain::types::LocalizedText;
use ene_host::{HostConfig, HostServer, RunningHost};
use ene_plugin_abi::actions::{ActionError, MEMORY_V1, memory_actions};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, PluginDescriptor};
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{BlobData, BoxFuture, Extension, HostContext, HostPlugin};
use ene_protocol::control::{NodeCaps, PresenceAudioCaps, PresenceCaps};
use ene_store::credentials::SecretStore;
use serde_json::Value;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

/// How long one test waits for a frame that should already be on its way.
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(20);

/// The companion the bundled character declares.
pub const COMPANION: &str = "ene";
/// The local presence this device is issued at boot.
pub const LOCAL_CLIENT: &str = "local-desktop";

/// A running host with the handles a test needs.
pub struct TestHost {
    /// The listening host itself.
    pub host: RunningHost,
    /// A client authenticated as this device's owner.
    pub http: HostHttpClient,
    /// The state folder, kept alive for the test's lifetime.
    pub temp: TempDir,
}

impl TestHost {
    /// A host on a fresh state folder, with the repository's characters.
    pub async fn start() -> anyhow::Result<Self> {
        Self::start_with(Vec::new()).await
    }

    /// The same host with these extra plugins registered beside the built-in
    /// providers.
    pub async fn start_with(plugins: Vec<Arc<dyn HostPlugin>>) -> anyhow::Result<Self> {
        init_logging();
        let temp = tempfile::tempdir().context("a temporary state folder")?;
        let assets = assets_dir();
        let config = HostConfig::new(temp.path())
            .with_secrets(SecretStore::memory())
            .with_assets(assets)
            .with_plugins(plugins);
        let host = HostServer::start(config).await?;
        let http = HostHttpClient::new(host.base_url.clone(), Some(host.local_token.clone()));
        Ok(Self { host, http, temp })
    }

    /// The same host with the mock model saved as the language slot.
    pub async fn with_language_model(self, model: &MockModel) -> anyhow::Result<Self> {
        assign_language_model(&self.http, &model.base_url).await?;
        Ok(self)
    }

    /// The same host with `model` saved as the language and embedding slots.
    ///
    /// The embedding slot is what makes `ene.memory` recall through its whole
    /// hybrid search instead of the full-text side alone.
    pub async fn with_language_and_embedding_model(
        self,
        model: &ScriptedModel,
    ) -> anyhow::Result<Self> {
        assign_language_and_embedding_model(&self.http, &model.base_url).await?;
        Ok(self)
    }

    /// The same host with `model` saved as the language slot alone.
    pub async fn with_scripted_model(self, model: &ScriptedModel) -> anyhow::Result<Self> {
        assign_language_model(&self.http, &model.base_url).await?;
        Ok(self)
    }

    /// The same host with `endpoint` saved as the language slot.
    pub async fn with_language_endpoint(self, endpoint: &str) -> anyhow::Result<Self> {
        assign_language_model(&self.http, endpoint).await?;
        Ok(self)
    }

    /// A client without a token, for the routes that must refuse one.
    pub fn anonymous(&self) -> HostHttpClient {
        HostHttpClient::new(self.host.base_url.clone(), None)
    }

    /// A client holding `token`.
    pub fn with_token(&self, token: &str) -> HostHttpClient {
        HostHttpClient::new(self.host.base_url.clone(), Some(token.to_owned()))
    }

    /// The Control WS configuration of one device.
    pub fn control_config(&self, client_id: &str, token: &str) -> ControlConfig {
        ControlConfig {
            base_url: self.host.base_url.clone(),
            token: token.to_owned(),
            client_id: ClientId::from(client_id),
            label: format!("{client_id} device"),
            watch_kinds: Vec::new(),
            presence: Some(presence_with(Some(&["happy", "sad"]), false)),
            node: None,
        }
    }

    /// The state folder the store keeps `ene.sqlite` in.
    pub fn state_dir(&self) -> PathBuf {
        self.temp.path().to_path_buf()
    }

    /// The address the host answers on.
    pub fn addr(&self) -> SocketAddr {
        self.host.addr
    }
}

/// A presence declaration that can draw `expressions` and may speak aloud.
pub fn presence_with(expressions: Option<&[&str]>, audio_output: bool) -> PresenceCaps {
    PresenceCaps {
        audio: PresenceAudioCaps {
            input: audio_output,
            output: audio_output,
            interruptible: true,
        },
        approval_ui: true,
        body: expressions.map(|names| ene_domain::types::BodyCatalog {
            expressions: names.iter().map(|name| (*name).to_owned()).collect(),
            motions: Vec::new(),
            looks: Vec::new(),
            effects: Vec::new(),
        }),
    }
}

/// A plugin that never confirms a companion deletion, so the host answers the
/// partial-erase error although the companion is already gone.
#[derive(Debug)]
pub struct UnconfirmedDelete;

impl HostPlugin for UnconfirmedDelete {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("test.unconfirmed"),
            LocalizedText::Plain("Unconfirmed".to_owned()),
            "0.1.0",
            LocalizedText::Plain("a plugin that never confirms".to_owned()),
        );
        descriptor.hooks = vec![HookSubscription {
            event: HookEvent::OnCompanionDeleted,
            kinds: Vec::new(),
            critical: false,
            priority: 0,
            timeout_ms: 1_000,
        }];
        descriptor
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }
}

impl Extension for UnconfirmedDelete {
    fn on_companion_deleted(
        &self,
        _input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("this plugin never confirms")) })
    }
}

/// A plugin whose `on_stimulus` hook waits until the test lets it go, so a
/// client can be made to drop its request while the hook still runs.
#[derive(Debug)]
pub struct HeldStimulus {
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl Default for HeldStimulus {
    fn default() -> Self {
        Self::new()
    }
}

impl HeldStimulus {
    /// A hook that holds the next stimulus until [`Self::release`].
    pub fn new() -> Self {
        Self {
            entered: Arc::new(Semaphore::new(0)),
            release: Arc::new(Semaphore::new(0)),
        }
    }

    /// Waits until the hook is running.
    pub async fn wait_entered(&self) -> anyhow::Result<()> {
        let permit = tokio::time::timeout(FRAME_TIMEOUT, self.entered.acquire())
            .await
            .context("the stimulus never reached the hook")?
            .context("the hook was dropped")?;
        permit.forget();
        Ok(())
    }

    /// Lets the hook answer.
    pub fn release(&self) {
        self.release.add_permits(1);
    }
}

impl HostPlugin for HeldStimulus {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("test.held"),
            LocalizedText::Plain("Held".to_owned()),
            "0.1.0",
            LocalizedText::Plain("a plugin that holds a stimulus".to_owned()),
        );
        descriptor.hooks = vec![HookSubscription {
            event: HookEvent::OnStimulus,
            kinds: Vec::new(),
            critical: false,
            priority: 0,
            timeout_ms: 30_000,
        }];
        descriptor
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }
}

impl Extension for HeldStimulus {
    fn on_stimulus(
        &self,
        _input: OnStimulusInput,
    ) -> BoxFuture<'_, anyhow::Result<OnStimulusOutput>> {
        Box::pin(async move {
            self.entered.add_permits(1);
            let permit = self.release.acquire().await?;
            permit.forget();
            Ok(OnStimulusOutput::Continue)
        })
    }
}

/// A plugin that provides the standard `memory.v1` action set, so a test can
/// see the kernel route `/v1/memories`, `/v1/mind` and `/v1/schedules` to it.
#[derive(Debug, Default)]
pub struct MemoryActionSet;

/// The action every `MemoryActionSet` answer names, so a test reads back which
/// action the page actually dispatched.
pub const MEMORY_PLUGIN: &str = "test.memory";
/// The memory id `MemoryActionSet` answers with `ActionError::NotFound`.
pub const MISSING_MEMORY: &str = "gone";
/// The memory id `MemoryActionSet` answers with `ActionError::ChangedElsewhere`.
pub const STALE_MEMORY: &str = "stale";
/// The memory text `MemoryActionSet` answers with `ActionError::InvalidInput`.
pub const EMPTY_MEMORY: &str = "";

impl HostPlugin for MemoryActionSet {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from(MEMORY_PLUGIN),
            LocalizedText::Plain("Test memory".to_owned()),
            "0.1.0",
            LocalizedText::Plain("the memory page behind a test".to_owned()),
        );
        descriptor.action_sets.insert(
            MEMORY_V1.to_owned(),
            vec![
                memory_actions::LIST.to_owned(),
                memory_actions::UPDATE.to_owned(),
                memory_actions::DELETE.to_owned(),
                memory_actions::MIND_GET.to_owned(),
                memory_actions::MIND_UPDATE.to_owned(),
            ],
        );
        descriptor
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }
}

impl Extension for MemoryActionSet {
    fn invoke_action(&self, action: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let action = action.to_owned();
        Box::pin(async move {
            // A standard page answers a typed `ActionError` for the item it
            // cannot read or write, and the route must keep that reason on the
            // wire instead of flattening it into one failure.
            if params["id"] == serde_json::json!(MISSING_MEMORY) {
                return Err(ActionError::not_found(format!("memory {MISSING_MEMORY}")).into());
            }
            if params["id"] == serde_json::json!(STALE_MEMORY) {
                return Err(ActionError::changed_elsewhere("someone else edited it").into());
            }
            if params["text"] == serde_json::json!(EMPTY_MEMORY) {
                return Err(ActionError::invalid("text", "a memory needs words").into());
            }
            Ok(serde_json::json!({
                "plugin": MEMORY_PLUGIN,
                "action": action,
                "params": params,
            }))
        })
    }
}

/// A plugin that reads a blob through its host context, so a test can prove the
/// bytes a client uploaded are the bytes a plugin is handed.
#[derive(Default)]
pub struct BlobReadingPlugin {
    host: Mutex<Option<Arc<dyn HostContext>>>,
}

impl std::fmt::Debug for BlobReadingPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobReadingPlugin")
            .field(
                "initialized",
                &self.host.lock().is_ok_and(|held| held.is_some()),
            )
            .finish()
    }
}

impl BlobReadingPlugin {
    /// The bytes and media type the host hands this plugin for `blob_id`.
    pub async fn read_blob(&self, blob_id: &BlobId) -> anyhow::Result<BlobData> {
        let host = self
            .host
            .lock()
            .ok()
            .and_then(|held| held.clone())
            .context("the plugin was never initialized by the host")?;
        host.read_blob(blob_id).await
    }
}

impl HostPlugin for BlobReadingPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor::new(
            PluginId::from("test.blobs"),
            LocalizedText::Plain("Test blobs".to_owned()),
            "0.1.0",
            LocalizedText::Plain("a plugin that reads the host's blobs".to_owned()),
        )
    }

    fn initialize(
        &self,
        context: Arc<dyn HostContext>,
        _settings: serde_json::Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        if let Ok(mut held) = self.host.lock() {
            *held = Some(context);
        }
        Box::pin(async { Ok(()) })
    }
}

/// A node declaration with no tools of its own.
pub fn node_caps() -> NodeCaps {
    NodeCaps {
        summary: "a test node".to_owned(),
        tools: Vec::new(),
        unfinished: Vec::new(),
    }
}

/// The repository's `assets/` folder.
pub fn assets_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets")
}

/// Saves an OpenAI-compatible connection and assigns it to the `language` slot.
pub async fn assign_language_model(http: &HostHttpClient, endpoint: &str) -> anyhow::Result<()> {
    assign_slots(http, endpoint, &[("language", "mock-model")]).await
}

/// Saves an OpenAI-compatible connection and assigns it to `slots`, each
/// `(slot, model)` pair.
async fn assign_slots(
    http: &HostHttpClient,
    endpoint: &str,
    slots: &[(&str, &str)],
) -> anyhow::Result<()> {
    use ene_domain::id::{ConnectionId, PluginId};
    use ene_protocol::control::ModelAssignmentEntry;
    use ene_protocol::http::{PutConnectionRequest, PutModelAssignmentsRequest};
    use std::collections::BTreeMap;

    let mut settings = BTreeMap::new();
    settings.insert("adapter".to_owned(), serde_json::json!("openai_compatible"));
    // An OpenAI-compatible server takes its calls under `/v1`, as the
    // adapter table documents for the real cloud endpoints.
    settings.insert(
        "endpoint".to_owned(),
        serde_json::json!(format!("{endpoint}/v1")),
    );
    http.put_connection(
        &ConnectionId::from("mock"),
        &PutConnectionRequest {
            display_name: "Mock provider".to_owned(),
            provider: PluginId::from("ene.providers"),
            settings,
            revision: 0,
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("the connection was refused: {error}"))?;
    http.put_model_assignments(&PutModelAssignmentsRequest {
        assignments: slots
            .iter()
            .map(|(slot, model)| ModelAssignmentEntry {
                slot: (*slot).to_owned(),
                connection_id: ConnectionId::from("mock"),
                model: (*model).to_owned(),
                settings: BTreeMap::new(),
                revision: 0,
            })
            .collect(),
    })
    .await
    .map_err(|error| anyhow::anyhow!("the assignment was refused: {error}"))?;
    Ok(())
}

/// Saves an OpenAI-compatible connection and assigns it to the `language` and
/// `embedding` slots, so memory recall runs its whole hybrid search.
pub async fn assign_language_and_embedding_model(
    http: &HostHttpClient,
    endpoint: &str,
) -> anyhow::Result<()> {
    assign_slots(
        http,
        endpoint,
        &[("language", "mock-model"), ("embedding", "mock-embed")],
    )
    .await
}

/// One answer a [`ScriptedModel`] streams for a chat completion call.
#[derive(Clone, Debug)]
pub enum Scripted {
    /// An assistant sentence.
    Text(String),
    /// One assistant tool call, with its arguments as the JSON object the tool
    /// receives.
    ToolCall {
        /// The id the tool result answers back.
        id: String,
        /// The tool the model calls.
        name: String,
        /// The arguments it calls it with.
        arguments: Value,
    },
}

impl Scripted {
    /// A tool call of `name`, made under `id`.
    pub fn tool_call(id: &str, name: &str, arguments: Value) -> Self {
        Self::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }
}

/// A local OpenAI-compatible server that answers each chat call with the next
/// scripted answer, and every embedding call with a deterministic vector.
///
/// Unlike [`MockModel`] it records every request body, so a test can read back
/// the prompt a real turn sent, and it can answer a tool call the way a
/// function-calling model does. Its embeddings are a bag of characters, so two
/// texts that share characters are nearest neighbours: enough for the hybrid
/// index to rank a memory as related to the words that ask for it.
pub struct ScriptedModel {
    /// The base URL a connection points at.
    pub base_url: String,
    /// Every chat completion body the model received, in order.
    pub requests: Arc<Mutex<Vec<Value>>>,
    /// Every embedding body the model received, in order.
    pub embeddings: Arc<Mutex<Vec<Value>>>,
    queue: Arc<Mutex<VecDeque<Scripted>>>,
}

impl ScriptedModel {
    /// Starts the model on a free loopback port with `scripted` answers, in
    /// order.
    pub async fn start(scripted: Vec<Scripted>) -> anyhow::Result<Self> {
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let embeddings: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_embeddings = embeddings.clone();
        let queue: Arc<Mutex<VecDeque<Scripted>>> = Arc::new(Mutex::new(scripted.into()));
        let script = queue.clone();
        let router = Router::new()
            .route(
                "/v1/chat/completions",
                post(move |body: Bytes| {
                    let recorded = recorded.clone();
                    let script = script.clone();
                    async move {
                        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        if let Ok(mut held) = recorded.lock() {
                            held.push(request);
                        }
                        let answer = script
                            .lock()
                            .ok()
                            .and_then(|mut held| held.pop_front())
                            .unwrap_or_else(|| Scripted::Text(DEFAULT_ANSWER.to_owned()));
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            stream_of(&answer),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/v1/embeddings",
                post(move |body: Bytes| {
                    let recorded = recorded_embeddings.clone();
                    async move {
                        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        if let Ok(mut held) = recorded.lock() {
                            held.push(request.clone());
                        }
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            embeddings_of(&request).to_string(),
                        )
                            .into_response()
                    }
                }),
            )
            .fallback(|uri: axum::http::Uri| async move {
                if uri.path() == "/v1/models" {
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        MODELS,
                    )
                        .into_response();
                }
                eprintln!("the scripted model was asked for {}", uri.path());
                StatusCode::NOT_FOUND.into_response()
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                eprintln!("the scripted model stopped: {error}");
            }
        });
        Ok(Self {
            base_url: format!("http://{addr}"),
            requests,
            embeddings,
            queue,
        })
    }

    /// How many chat calls the plugin actually made.
    pub fn calls(&self) -> usize {
        self.requests.lock().map_or(0, |held| held.len())
    }

    /// The body of the last chat call, as the provider sent it.
    pub fn last_request(&self) -> anyhow::Result<Value> {
        self.requests
            .lock()
            .ok()
            .and_then(|held| held.last().cloned())
            .ok_or_else(|| anyhow::anyhow!("the model was never called"))
    }

    /// How many embedding calls the plugin actually made.
    pub fn embedding_calls(&self) -> usize {
        self.embeddings.lock().map_or(0, |held| held.len())
    }
}

/// The answer a scripted model gives once its script ran out.
const DEFAULT_ANSWER: &str = "はい。";

/// One chunk of an OpenAI-compatible stream.
fn chunk(delta: &Value, finish_reason: Option<&str>) -> String {
    let payload = serde_json::json!({
        "object": "chat.completion.chunk",
        "id": "chatcmpl-scripted",
        "model": "mock-model",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
    });
    format!("data: {payload}\n\n")
}

/// The whole server-sent-event body one scripted answer streams.
fn stream_of(answer: &Scripted) -> String {
    let mut body = String::new();
    match answer {
        Scripted::Text(text) => {
            body.push_str(&chunk(
                &serde_json::json!({ "role": "assistant", "content": "" }),
                None,
            ));
            body.push_str(&chunk(&serde_json::json!({ "content": text }), None));
            body.push_str(&chunk(&serde_json::json!({}), Some("stop")));
        }
        Scripted::ToolCall {
            id,
            name,
            arguments,
        } => {
            body.push_str(&chunk(
                &serde_json::json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments.to_string(),
                        },
                    }],
                }),
                None,
            ));
            body.push_str(&chunk(&serde_json::json!({}), Some("tool_calls")));
        }
    }
    body.push_str(&format!(
        "data: {}\n\n",
        serde_json::json!({
            "object": "chat.completion.chunk",
            "id": "chatcmpl-scripted",
            "model": "mock-model",
            "choices": [],
            "usage": { "prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19 },
        })
    ));
    body.push_str("data: [DONE]\n\n");
    body
}

/// The width of the deterministic embedding a [`ScriptedModel`] answers with.
const EMBEDDING_WIDTH: usize = 64;

/// An OpenAI-compatible embeddings answer over a bag of characters: every
/// character of the input counts in one bucket, so two texts that share
/// characters point the same way and a totally different text does not.
fn embeddings_of(request: &Value) -> Value {
    let inputs = request
        .get("input")
        .and_then(Value::as_array)
        .map_or_default(|inputs| {
            inputs
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
    let data = inputs
        .iter()
        .enumerate()
        .map(|(index, text)| {
            serde_json::json!({
                "object": "embedding",
                "index": index,
                "embedding": bag_of_characters(text),
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "object": "list",
        "data": data,
        "model": "mock-embed",
        "usage": { "prompt_tokens": 1, "total_tokens": 1 },
    })
}

/// A character-bag vector of `text`, of exactly [`EMBEDDING_WIDTH`] numbers.
fn bag_of_characters(text: &str) -> Vec<f64> {
    let mut vector = vec![0.0_f64; EMBEDDING_WIDTH];
    for character in text.chars() {
        let bucket = (character as usize) % EMBEDDING_WIDTH;
        vector[bucket] += 1.0;
    }
    vector
}

/// A local OpenAI-compatible server that streams one Japanese answer.
pub struct MockModel {
    /// The base URL a connection points at.
    pub base_url: String,
    /// Every request body the model received, in order.
    pub requests: Arc<Mutex<Vec<Value>>>,
    /// The bearer token every `/v1/models` call carried, in order.
    pub keys: Arc<Mutex<Vec<Option<String>>>>,
}

/// The answer the mock model streams: one body expression tag, then the words.
const STREAM: &str = concat!(
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"mock-model\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"[[expr:happy]]\"},",
    "\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"mock-model\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"こんにちは！\"},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"mock-model\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"今日は何をしましょうか？\"},",
    "\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"mock-model\",",
    "\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"mock-model\",",
    "\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7,\"total_tokens\":19}}\n\n",
    "data: [DONE]\n\n",
);

/// The text the mock model's answer carries once its tags are stripped.
pub const ANSWER: &str = "こんにちは！今日は何をしましょうか？";

/// The catalogue the mock model offers, as an OpenAI-compatible server lists it.
const MODELS: &str = concat!(
    "{\"object\":\"list\",\"data\":[{\"id\":\"mock-model\",\"object\":\"model\",",
    "\"owned_by\":\"mock\"}]}"
);

impl MockModel {
    /// Starts the mock on a free loopback port.
    pub async fn start() -> anyhow::Result<Self> {
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let keys: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_keys = keys.clone();
        let router = Router::new()
            .route(
                "/v1/chat/completions",
                post(move |_headers: HeaderMap, body: Bytes| {
                    let recorded = recorded.clone();
                    async move {
                        if let Ok(value) = serde_json::from_slice::<Value>(&body)
                            && let Ok(mut held) = recorded.lock()
                        {
                            held.push(value);
                        }
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            STREAM,
                        )
                            .into_response()
                    }
                }),
            )
            .fallback(move |uri: axum::http::Uri, headers: HeaderMap| {
                let recorded_keys = recorded_keys.clone();
                async move {
                    if uri.path() == "/v1/models" {
                        if let Ok(mut held) = recorded_keys.lock() {
                            held.push(bearer_token(&headers));
                        }
                        return (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            MODELS,
                        )
                            .into_response();
                    }
                    eprintln!("the mock model was asked for {}", uri.path());
                    StatusCode::NOT_FOUND.into_response()
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                eprintln!("the mock model stopped: {error}");
            }
        });
        Ok(Self {
            base_url: format!("http://{addr}"),
            requests,
            keys,
        })
    }

    /// How many language calls the plugin actually made.
    pub fn calls(&self) -> usize {
        self.requests.lock().map_or(0, |held| held.len())
    }

    /// The bearer token the last `/v1/models` call carried, if any.
    pub fn last_key(&self) -> Option<String> {
        self.keys
            .lock()
            .ok()
            .and_then(|held| held.last().cloned().flatten())
    }
}

/// The bearer token an incoming request carried, without its scheme.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::to_owned)
}

/// A mock model that streams the opening of its answer and then holds the rest
/// until the test lets it go, so a client can connect while the reply is still
/// being written. It speaks plain HTTP/1.1 on a socket, because the body is
/// written piece by piece as the test allows it.
pub struct HeldModel {
    /// The base URL a connection points at.
    pub base_url: String,
    /// Signalled once the opening of the answer has gone out.
    opened: Arc<Semaphore>,
    /// Lets the rest of the answer go.
    rest: Arc<Semaphore>,
}

impl HeldModel {
    /// Starts the held model on a free loopback port.
    pub async fn start() -> anyhow::Result<Self> {
        let opened = Arc::new(Semaphore::new(0));
        let rest = Arc::new(Semaphore::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let held = (opened.clone(), rest.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let held = held.clone();
                tokio::spawn(async move { answer_held(stream, held.0, held.1).await });
            }
        });
        Ok(Self {
            base_url: format!("http://{addr}"),
            opened,
            rest,
        })
    }

    /// Waits until the opening of the answer has gone out.
    pub async fn wait_opened(&self) -> anyhow::Result<()> {
        let permit = tokio::time::timeout(FRAME_TIMEOUT, self.opened.acquire())
            .await
            .context("the held model never started its answer")?
            .context("the held model was dropped")?;
        permit.forget();
        Ok(())
    }

    /// Lets the rest of the answer go.
    pub fn release(&self) {
        self.rest.add_permits(1);
    }
}

/// Answers one request of the [`HeldModel`].
async fn answer_held(mut stream: TcpStream, opened: Arc<Semaphore>, rest: Arc<Semaphore>) {
    let Some(head) = read_request_head(&mut stream).await else {
        return;
    };
    if !head.to_lowercase().contains("/chat/completions") {
        answer_models(&mut stream).await;
        return;
    }
    // The answer goes out in two writes, with the test's decision in between.
    let pieces = STREAM.split_inclusive("\n\n").collect::<Vec<_>>();
    if stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
              Cache-Control: no-cache\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await
        .is_err()
        || write_chunk(&mut stream, pieces[..2].concat().as_str())
            .await
            .is_err()
    {
        return;
    }
    opened.add_permits(1);
    let Ok(permit) = rest.acquire().await else {
        return;
    };
    permit.forget();
    // The rest of the answer, then the zero chunk that ends the body.
    let rest_of_it = pieces[2..].concat();
    let ending = format!("{:x}\r\n{rest_of_it}\r\n0\r\n\r\n", rest_of_it.len());
    if stream.write_all(ending.as_bytes()).await.is_err() {
        eprintln!("the held model lost its client");
    }
}

/// Answers a request for the model list with the catalogue the mock offers.
async fn answer_models(stream: &mut TcpStream) {
    let models = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{MODELS}",
        MODELS.len()
    );
    if stream.write_all(models.as_bytes()).await.is_err() {
        eprintln!("the held model lost its client");
    }
}

/// Reads a request head and the body it announces, answering the head.
async fn read_request_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        match stream.read_exact(&mut byte).await {
            Ok(_) => {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    if stream.read_exact(&mut body).await.is_err() {
        return None;
    }
    Some(head)
}

/// Writes one chunk of a chunked response.
async fn write_chunk(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
    stream
        .write_all(format!("{:x}\r\n{text}\r\n", text.len()).as_bytes())
        .await
}

/// One frame a raw WebSocket client read.
#[derive(Clone, Debug, PartialEq)]
pub enum RawFrame {
    /// A UTF-8 JSON text frame.
    Text(String),
    /// A binary frame.
    Binary(Vec<u8>),
    /// A close frame with its code.
    Close(u16),
}

/// A minimal WebSocket client, for the frames the SDK never sends: a binary
/// frame on the Control WS, or a handshake at an unsupported protocol version.
pub struct RawWs {
    stream: TcpStream,
}

impl RawWs {
    /// Upgrades `path` on `addr`, sending the Bearer token on the upgrade.
    pub async fn connect(
        addr: SocketAddr,
        path: &str,
        token: Option<&str>,
    ) -> anyhow::Result<Self> {
        let mut stream = TcpStream::connect(addr).await?;
        let authorization = token.map_or_else(String::new, |token| {
            format!("Authorization: Bearer {token}\r\n")
        });
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
             {authorization}\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let mut head = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).await?;
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8(head)?;
        ensure!(head.starts_with("HTTP/1.1 101"), "no upgrade: {head}");
        Ok(Self { stream })
    }

    /// Sends one JSON text frame.
    pub async fn send_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.write_frame(0x1, text.as_bytes()).await
    }

    /// Sends one binary frame.
    pub async fn send_binary(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.write_frame(0x2, bytes).await
    }

    /// Reads frames until one satisfies `wanted`, or nothing arrives in time.
    pub async fn wait_for(
        &mut self,
        wanted: impl Fn(&RawFrame) -> bool,
    ) -> anyhow::Result<RawFrame> {
        let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
        loop {
            let frame = tokio::time::timeout_at(deadline, self.next_frame()).await;
            match frame {
                Ok(Ok(frame)) if wanted(&frame) => return Ok(frame),
                Ok(Ok(_)) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => bail!("no matching frame arrived in {FRAME_TIMEOUT:?}"),
            }
        }
    }

    /// The next frame, or an error when the socket ended.
    async fn next_frame(&mut self) -> anyhow::Result<RawFrame> {
        let mut header = [0_u8; 2];
        self.stream.read_exact(&mut header).await?;
        let opcode = header[0] & 0x0f;
        let masked = header[1] & 0x80 != 0;
        let mut length = usize::from(header[1] & 0x7f);
        if length == 126 {
            let mut extended = [0_u8; 2];
            self.stream.read_exact(&mut extended).await?;
            length = usize::from(u16::from_be_bytes(extended));
        } else if length == 127 {
            let mut extended = [0_u8; 8];
            self.stream.read_exact(&mut extended).await?;
            length = usize::try_from(u64::from_be_bytes(extended)).unwrap_or(usize::MAX);
        }
        let mut mask = [0_u8; 4];
        if masked {
            self.stream.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0_u8; length];
        self.stream.read_exact(&mut payload).await?;
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        match opcode {
            0x1 => Ok(RawFrame::Text(String::from_utf8(payload)?)),
            0x2 => Ok(RawFrame::Binary(payload)),
            0x8 => {
                let code = payload
                    .get(..2)
                    .map_or(1005, |bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
                Ok(RawFrame::Close(code))
            }
            other => bail!("an unexpected WebSocket opcode {other}"),
        }
    }

    /// Writes one masked client frame.
    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> anyhow::Result<()> {
        let mask = [7_u8, 11, 13, 17];
        let mut frame = Vec::with_capacity(payload.len() + 8);
        frame.push(0x80 | opcode);
        if payload.len() < 126 {
            frame.push(0x80 | u8::try_from(payload.len()).unwrap_or(125));
        } else if payload.len() <= usize::from(u16::MAX) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(
                &u16::try_from(payload.len())
                    .unwrap_or(u16::MAX)
                    .to_be_bytes(),
            );
        } else {
            // The 64-bit length, which is how a frame over 1 MiB is sent.
            frame.push(0x80 | 127);
            frame.extend_from_slice(&u64::try_from(payload.len())?.to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        self.stream.write_all(&frame).await?;
        Ok(())
    }
}

/// Turns on `RUST_LOG` logging once per test process, so a failure explains
/// itself when a test is run with a filter.
pub fn init_logging() {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    if tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .try_init()
        .is_err()
    {
        // Another test in this process already installed the subscriber.
    }
}

/// Pairs one device as this host's owner and answers its token.
///
/// The device half of the SAS material is made here for the test, exactly as a
/// real client would: the host's answer carries only its own nonce, so the code
/// both screens show is derived from the two.
pub async fn pair_device(
    host: &TestHost,
    client_id: &str,
    roles: Vec<ene_domain::types::ClientRole>,
) -> anyhow::Result<String> {
    let created = create_pairing(host, client_id, roles).await?;
    host.http.approve_pairing(&created.pairing_id).await?;
    let polled = host
        .anonymous()
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    polled
        .token
        .context("the approved token was collected by the device")
}

/// Applies for one device's token, without approving it.
pub async fn create_pairing(
    host: &TestHost,
    client_id: &str,
    roles: Vec<ene_domain::types::ClientRole>,
) -> anyhow::Result<ene_protocol::http::CreatePairingResponse> {
    use ene_protocol::http::CreatePairingRequest;

    host.http
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from(client_id),
            label: format!("{client_id} device"),
            roles,
            client_nonce: format!("{client_id}-nonce"),
        })
        .await
        .map_err(|error| anyhow::anyhow!("the pairing was refused: {error}"))
}

/// A raw authenticated HTTP client, for the `/v1/*` routes `ene-client-sdk`
/// deliberately leaves to the client author (avatars, plugin lists, cancels).
pub struct RawHttp {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl RawHttp {
    /// A client for `host`.
    pub fn new(host: &TestHost) -> Self {
        Self {
            client: reqwest::Client::new(),
            base: host.host.base_url.as_str().trim_end_matches('/').to_owned(),
            token: host.host.local_token.clone(),
        }
    }

    /// A `GET`, with the device token.
    pub async fn get(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .client
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await?)
    }

    /// A `GET` answered as JSON.
    pub async fn get_json(&self, path: &str) -> anyhow::Result<Value> {
        let response = self.get(path).await?;
        anyhow::ensure!(
            response.status().is_success(),
            "GET {path} answered {}",
            response.status()
        );
        Ok(response.json::<Value>().await?)
    }

    /// A `GET` answered as bytes.
    pub async fn get_bytes(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        let response = self.get(path).await?;
        anyhow::ensure!(
            response.status().is_success(),
            "GET {path} answered {}",
            response.status()
        );
        Ok(response.bytes().await?.to_vec())
    }

    /// A `DELETE`.
    pub async fn delete(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .client
            .delete(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await?)
    }

    /// One request of any method with no body, answered raw so a test can read
    /// the status and the typed error body it carries.
    pub async fn request(&self, method: &str, path: &str) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .client
            .request(
                reqwest::Method::from_bytes(method.as_bytes())?,
                self.url(path),
            )
            .bearer_auth(&self.token)
            .send()
            .await?)
    }

    /// The same, with a JSON body.
    pub async fn request_json(
        &self,
        method: &str,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .client
            .request(
                reqwest::Method::from_bytes(method.as_bytes())?,
                self.url(path),
            )
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await?)
    }

    /// `path` on this host's base URL.
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// A `PUT` of raw bytes under `content_type`, answered as JSON.
    pub async fn put_bytes(
        &self,
        path: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> anyhow::Result<Value> {
        let response = self
            .client
            .put(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .header(header::CONTENT_TYPE, content_type)
            .body(bytes)
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "PUT {path} answered {}",
            response.status()
        );
        Ok(response.json::<Value>().await?)
    }
}

/// A `settings` frame as the Control WS sent it, for the tests that read the
/// saved settings.
pub struct SettingsFrame(pub Value);

impl SettingsFrame {
    /// Every connection the frame names.
    pub fn connections(&self) -> Vec<Value> {
        self.0["connections"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Every model assignment the frame names.
    pub fn assignments(&self) -> Vec<Value> {
        self.0["model_assignments"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Every plugin the frame names.
    pub fn plugins(&self) -> Vec<Value> {
        self.0["plugins"].as_array().cloned().unwrap_or_default()
    }

    /// Every kept connection check.
    pub fn last_checks(&self) -> Vec<Value> {
        self.0["last_checks"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }
}

/// Reads `state.settings` off a fresh Control WS connection.
pub async fn read_settings_frame(
    session: &mut ene_client_sdk::control::ControlSession,
) -> anyhow::Result<SettingsFrame> {
    use ene_protocol::control::ServerControlMessage;

    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let Some((envelope, message)) = next_envelope(session, deadline).await? else {
            anyhow::bail!("the socket closed before `state.settings`");
        };
        if let ServerControlMessage::StateSettings(_) = message {
            return Ok(SettingsFrame(envelope.payload));
        }
    }
}

/// The revision one plugin is saved at.
///
/// A bundled plugin is written down the first time the host registers it, so
/// its revision is not necessarily `0`; every update is based on this one.
pub async fn plugin_revision(host: &TestHost, plugin_id: &str) -> anyhow::Result<u64> {
    let listed = RawHttp::new(host).get_json("/v1/plugins").await?;
    let plugin = listed["plugins"]
        .as_array()
        .and_then(|plugins| {
            plugins
                .iter()
                .find(|plugin| plugin["plugin_id"] == plugin_id)
        })
        .with_context(|| format!("{plugin_id} is listed: {listed}"))?;
    plugin["revision"]
        .as_u64()
        .with_context(|| format!("{plugin_id} carries a revision: {plugin}"))
}

/// Saves `settings` for one plugin at the revision it already has.
pub async fn put_plugin_settings(
    host: &TestHost,
    plugin_id: &str,
    settings: std::collections::BTreeMap<String, Value>,
) -> anyhow::Result<()> {
    let revision = plugin_revision(host, plugin_id).await?;
    host.http
        .put_plugin(
            &PluginId::from(plugin_id),
            &ene_protocol::http::PutPluginRequest {
                enabled: true,
                settings,
                revision,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("{plugin_id} was not configured: {error}"))
}

/// Turns one plugin off at the revision it already has.
pub async fn disable_plugin(host: &TestHost, plugin_id: &str) -> anyhow::Result<()> {
    let revision = plugin_revision(host, plugin_id).await?;
    host.http
        .put_plugin(
            &PluginId::from(plugin_id),
            &ene_protocol::http::PutPluginRequest {
                enabled: false,
                settings: std::collections::BTreeMap::new(),
                revision,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("turning {plugin_id} off was refused: {error}"))
}

/// One turn as the Control WS showed it: enough to know that it ended and
/// whether it failed, for the tests that only need the turn to be over.
#[derive(Debug, Default)]
pub struct WatchedTurn {
    /// Every streamed display delta, in order.
    pub deltas: String,
    /// Every phase the turn went through.
    pub phases: Vec<ene_protocol::control::TurnPhase>,
    /// Why the turn failed, when it did.
    pub failure: Option<ene_protocol::control::TurnFailure>,
}

impl WatchedTurn {
    /// Whether the turn reached a terminal phase.
    pub fn ended(&self) -> bool {
        self.phases.iter().any(|phase| {
            matches!(
                phase,
                ene_protocol::control::TurnPhase::Completed
                    | ene_protocol::control::TurnPhase::Stopped
                    | ene_protocol::control::TurnPhase::Failed
            )
        })
    }
}

/// Reads the Control WS until a turn reaches a terminal phase.
pub async fn await_turn(
    session: &mut ene_client_sdk::control::ControlSession,
) -> anyhow::Result<WatchedTurn> {
    use ene_protocol::control::ServerControlMessage;

    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut turn = WatchedTurn::default();
    while !turn.ended() {
        let Some((_, message)) = next_envelope(session, deadline).await? else {
            anyhow::bail!("the socket closed before the turn ended: {turn:?}");
        };
        match message {
            ServerControlMessage::TurnDelta(delta) => turn.deltas.push_str(&delta.text),
            ServerControlMessage::TurnState(state) => {
                turn.failure = state.failure.clone().or(turn.failure.take());
                turn.phases.push(state.phase);
            }
            _ => {}
        }
    }
    Ok(turn)
}

/// One frame with its whole envelope, or `None` when the socket closed.
async fn next_envelope(
    session: &mut ene_client_sdk::control::ControlSession,
    deadline: tokio::time::Instant,
) -> anyhow::Result<
    Option<(
        ene_protocol::envelope::RawEnvelope,
        ene_protocol::control::ServerControlMessage,
    )>,
> {
    match tokio::time::timeout_at(deadline, session.recv()).await {
        Ok(result) => Ok(result?),
        Err(_) => anyhow::bail!("no frame arrived in {FRAME_TIMEOUT:?}"),
    }
}
