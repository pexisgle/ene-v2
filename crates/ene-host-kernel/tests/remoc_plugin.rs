//! End-to-end proof that `ene-host-kernel`'s real `PluginRegistry` and SQLite
//! `CoreStore` run a plugin over a `remoc` connection with zero changes to the
//! kernel: hooks, KV/FTS5 index callbacks, typed `ActionError` mapping, and the
//! fail-closed `Deny` a crash earns — even one that happens while nobody is
//! calling the plugin.

use ene_domain::id::{CompanionId, ConnectionId, PluginId, TurnId, WorkSessionId};
use ene_domain::safety::{CallScope, CallTarget, FrozenCall, ToolApprovalContext};
use ene_domain::types::{ErrorReason, LocalizedText, Modality, ModelPriority, WorkOrigin};
use ene_host_kernel::models::{StoredConnection, StoredModelAssignment};
use ene_host_kernel::plugins::{BeforeToolDecision, PluginHealth, PluginRegistry};
use ene_host_kernel::{Kernel, PluginConfig};
use ene_plugin_abi::actions::ActionError;
use ene_plugin_abi::descriptor::{
    DataClass, HookEvent, HookSubscription, PluginDescriptor, ProviderDecl,
};
use ene_plugin_abi::hooks::{BeforeToolInput, BeforeToolVerdict};
use ene_plugin_abi::host::{
    ActionRpcError, Client as _, Extension, HostContext, HostPlugin, IndexDocument, IndexQuery,
    ModelProvider, PluginHandle, ProviderProbeResult, RpcError, SessionControl, SessionExports,
    binary_channel,
};
use ene_plugin_abi::model::{ProviderConnectionConfig, ProviderModelInfo, TtsAudio, TtsRequest};
use ene_plugin_abi::rpc::serve_plugin_io;
use ene_store::{CoreStore, SettingsStore, credentials::SecretStore};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// A critical `before_tool` guard whose session reaches its host over the
/// connection the kernel gave it, exactly as an out-of-process plugin does.
#[derive(Debug)]
struct GuardPlugin;

impl GuardPlugin {
    fn descriptor() -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("remoc.guard"),
            LocalizedText::Plain("Remoc Guard".to_owned()),
            "0.1.0",
            LocalizedText::Plain("Critical before_tool guard over remoc".to_owned()),
        );
        descriptor.hooks =
            vec![HookSubscription::critical(HookEvent::BeforeTool, 3_000).with_priority(10)];
        descriptor
    }
}

impl HostPlugin for GuardPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        Self::descriptor()
    }

    fn start(
        &self,
        context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        let session = Arc::new(GuardSession { host: context });
        std::future::ready(Ok(SessionExports::new()
            .with_extension(Arc::clone(&session))
            .with_shutdown(session)))
    }
}

/// One started guard session, around the host the kernel handed it.
struct GuardSession {
    host: HostContext,
}

impl std::fmt::Debug for GuardSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardSession").finish_non_exhaustive()
    }
}

impl SessionControl for GuardSession {}

impl Extension for GuardSession {
    async fn before_tool(&self, input: BeforeToolInput) -> Result<BeforeToolVerdict, RpcError> {
        if input.call.tool_name() == "dangerous" {
            return Ok(BeforeToolVerdict::Deny {
                reason: "blocked over remoc".to_owned(),
            });
        }
        Ok(BeforeToolVerdict::Allow)
    }

    async fn invoke_action(&self, action: String, _params: Value) -> Result<Value, ActionRpcError> {
        let host = &self.host;
        match action.as_str() {
            "sqlite.roundtrip" => {
                let applied = host
                    .storage_compare_and_set("counter", None, Some(json!(1)), DataClass::Settings)
                    .await
                    .map_err(|error| ActionRpcError::Remote(error.to_string()))?;
                host.index_put(IndexDocument {
                    id: "memo-1".to_owned(),
                    companion_id: Some(CompanionId::from("ene")),
                    data_class: DataClass::Conversation,
                    text: "桜並木を歩いた思い出".to_owned(),
                    metadata: json!({ "kind": "episodic" }),
                    embedding: None,
                    embedding_space_id: None,
                })
                .await
                .map_err(|error| ActionRpcError::Remote(error.to_string()))?;
                let hits = host
                    .index_search(IndexQuery {
                        companion_id: Some(CompanionId::from("ene")),
                        include_shared: true,
                        text: Some("桜".to_owned()),
                        limit: 5,
                        ..IndexQuery::default()
                    })
                    .await
                    .map_err(|error| ActionRpcError::Remote(error.to_string()))?;
                Ok(json!({ "applied": applied, "hit_count": hits.len() }))
            }
            "missing" => Err(ActionRpcError::from(ActionError::not_found(
                "not in remoc plugin",
            ))),
            _ => Ok(Value::Null),
        }
    }
}

/// A kernel over a fresh in-memory store, with nothing registered yet.
async fn kernel() -> anyhow::Result<(Kernel, CoreStore)> {
    let store = CoreStore::open_in_memory().await?;
    let settings = SettingsStore::memory();
    let secrets = SecretStore::memory();
    let registry =
        Arc::new(PluginRegistry::load(store.clone(), settings.clone(), secrets.clone()).await?);
    let kernel = Kernel::new(store.clone(), settings, secrets, registry, None).await?;
    Ok((kernel, store))
}

/// Serves one `GuardPlugin` over an in-memory connection and answers the handle
/// the kernel holds on it, plus the task answering as the plugin.
async fn connect() -> anyhow::Result<(Arc<PluginHandle>, JoinHandle<()>)> {
    let (host_io, plugin_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        drop(serve_plugin_io(Arc::new(GuardPlugin), plugin_io).await);
    });
    let plugin = Arc::new(PluginHandle::connect_io(host_io).await?);
    Ok((plugin, server))
}

fn frozen_call(name: &str) -> (FrozenCall, ToolApprovalContext) {
    (
        FrozenCall::new(
            CallTarget::Core,
            name.to_owned(),
            json!({}),
            CallScope::DialogueTurn {
                turn_id: TurnId::new_uuid(),
            },
        ),
        ToolApprovalContext {
            work_session_id: WorkSessionId::new_uuid(),
            goal: "kernel remoc test".to_owned(),
            origin: WorkOrigin::User,
            recent_observation_text: None,
            recent_turns: Vec::new(),
            answer: None,
            tool: None,
            work_folders: Vec::new(),
        },
    )
}

#[tokio::test]
async fn kernel_runs_remoc_plugin_over_real_sqlite_and_fails_closed_on_drop() -> anyhow::Result<()>
{
    let (kernel, store) = kernel().await?;
    let (plugin, server) = connect().await?;
    let plugin_id = kernel.register_plugin(plugin, false).await?;

    // 1. Critical before_tool works over remoc.
    let (allow_call, allow_ctx) = frozen_call("read_file");
    assert_eq!(
        kernel.evaluate_before_tool(&allow_call, &allow_ctx).await?,
        BeforeToolDecision::Allow
    );
    let (deny_call, deny_ctx) = frozen_call("dangerous");
    assert_eq!(
        kernel.evaluate_before_tool(&deny_call, &deny_ctx).await?,
        BeforeToolDecision::Deny("blocked over remoc".to_owned())
    );

    // 2. HostContext callbacks write into real SQLite plugin_kv & Japanese FTS5
    //    plugin_index.
    let roundtrip = kernel
        .invoke_plugin_action(&plugin_id, "sqlite.roundtrip", Value::Null)
        .await?;
    assert_eq!(roundtrip, json!({ "applied": true, "hit_count": 1 }));
    let persisted = store.kv_get(&plugin_id, "counter").await?;
    assert!(persisted.is_some());

    // 3. ActionError::NotFound maps to ErrorReason::NotFound at the kernel
    //    boundary.
    let err = kernel
        .invoke_plugin_action(&plugin_id, "missing", Value::Null)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected NotFound"))?;
    assert_eq!(err.reason, ErrorReason::NotFound);

    // 4. Abruptly aborting the remote plugin triggers fail-closed Deny!
    server.abort();
    drop(server.await);
    let verdict = kernel.evaluate_before_tool(&allow_call, &allow_ctx).await?;
    assert!(
        matches!(&verdict, BeforeToolDecision::Deny(reason) if reason.contains("remoc.guard")),
        "expected fail-closed Deny after remote disconnect, got {verdict:?}"
    );
    Ok(())
}

#[tokio::test]
async fn an_idle_crash_trips_the_plugin_without_waiting_for_a_call() -> anyhow::Result<()> {
    let (kernel, _store) = kernel().await?;
    let (plugin, server) = connect().await?;
    let plugin_id = kernel.register_plugin(plugin, false).await?;
    assert!(
        matches!(view_health(&kernel, &plugin_id)?, PluginHealth::Healthy),
        "a plugin that answered its handshake is healthy"
    );

    // Nobody calls the plugin: the crash is noticed by the watcher waiting on
    // its `closed()`, not by a failing hook.
    server.abort();
    drop(server.await);

    let tripped = wait_for_health(&kernel, &plugin_id, |health| {
        matches!(health, PluginHealth::Tripped { reason } if reason.contains("disconnected"))
    })
    .await;
    assert!(
        tripped,
        "the kernel marks an idle plugin that stopped answering as tripped: {:?}",
        view_health(&kernel, &plugin_id)?
    );

    // The critical hook of a tripped plugin fails closed.
    let (call, ctx) = frozen_call("read_file");
    let verdict = kernel.evaluate_before_tool(&call, &ctx).await?;
    assert!(
        matches!(&verdict, BeforeToolDecision::Deny(reason) if reason.contains("remoc.guard")),
        "a tripped critical hook denies, got {verdict:?}"
    );
    Ok(())
}

/// The health the settings screen shows for one plugin.
fn view_health(kernel: &Kernel, plugin_id: &PluginId) -> anyhow::Result<PluginHealth> {
    kernel
        .list_plugins()
        .into_iter()
        .find(|view| &view.descriptor.id == plugin_id)
        .map(|view| view.health)
        .ok_or_else(|| anyhow::anyhow!("{plugin_id} is listed"))
}

/// Polls the health of one plugin until it matches, answering whether it did
/// within the short window a proactive check needs.
async fn wait_for_health(
    kernel: &Kernel,
    plugin_id: &PluginId,
    matched: impl Fn(&PluginHealth) -> bool,
) -> bool {
    for _ in 0..100 {
        if view_health(kernel, plugin_id).is_ok_and(|health| matched(&health)) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn load_failure_surfaces_reason_in_views_and_fail_closed_verdict() -> anyhow::Result<()> {
    let store = CoreStore::open_in_memory().await?;
    let settings = SettingsStore::memory();
    let secrets = SecretStore::memory();

    // First run: register the critical guard plugin so its critical hook metadata
    // persists.
    {
        let registry =
            Arc::new(PluginRegistry::load(store.clone(), settings.clone(), secrets.clone()).await?);
        let kernel = Kernel::new(
            store.clone(),
            settings.clone(),
            secrets.clone(),
            registry,
            None,
        )
        .await?;
        let (plugin, server) = connect().await?;
        kernel.register_plugin(plugin, false).await?;
        server.abort();
    }

    // Second run: the plugin fails to load (e.g. ABI mismatch).
    let registry =
        Arc::new(PluginRegistry::load(store.clone(), settings.clone(), secrets.clone()).await?);
    let kernel = Kernel::new(store, settings, secrets, registry, None).await?;
    kernel.record_plugin_load_failure(
        PluginId::from("remoc.guard"),
        "plugin ABI version mismatch: expected 1, peer declared 2",
    );
    kernel.record_plugin_load_failure(PluginId::from("ext.new_bad"), "no executable found");

    let views = kernel.list_plugins();
    let guard_view = views
        .iter()
        .find(|view| view.descriptor.id.as_str() == "remoc.guard")
        .ok_or_else(|| anyhow::anyhow!("persisted guard plugin should appear in views"))?;
    assert!(!guard_view.loaded);
    assert!(matches!(
        &guard_view.health,
        PluginHealth::Tripped { reason } if reason.contains("ABI version mismatch")
    ));
    let new_bad = views
        .iter()
        .find(|view| view.descriptor.id.as_str() == "ext.new_bad")
        .ok_or_else(|| anyhow::anyhow!("newly failed external plugin should appear in views"))?;
    assert!(!new_bad.loaded);

    let (call, ctx) = frozen_call("read_file");
    let verdict = kernel.evaluate_before_tool(&call, &ctx).await?;
    assert!(
        matches!(&verdict, BeforeToolDecision::Deny(reason) if reason.contains("ABI version mismatch")),
        "expected fail-closed Deny carrying exact load failure reason, got {verdict:?}"
    );
    Ok(())
}

/// A plugin whose session control blocks the first shutdown until the test
/// lets it go, so a `configure` can be paused mid-transition.
struct GatePlugin {
    gate: Arc<ShutdownGate>,
}

/// A one-shot gate: the first `shutdown` that finds it armed blocks until the
/// test opens it.
struct ShutdownGate {
    armed: AtomicBool,
    started: tokio::sync::Semaphore,
    proceed: tokio::sync::Notify,
}

impl ShutdownGate {
    fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            started: tokio::sync::Semaphore::new(0),
            proceed: tokio::sync::Notify::new(),
        }
    }
}

struct GateSession {
    gate: Arc<ShutdownGate>,
}

impl SessionControl for GateSession {
    async fn shutdown(&self) -> Result<(), RpcError> {
        if self.gate.armed.swap(false, Ordering::SeqCst) {
            self.gate.started.add_permits(1);
            self.gate.proceed.notified().await;
        }
        Ok(())
    }
}

impl Extension for GateSession {}

impl HostPlugin for GatePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("remoc.gate"),
            LocalizedText::Plain("Gate".to_owned()),
            "0.1.0",
            LocalizedText::Plain("a plugin whose shutdown can be paused".to_owned()),
        );
        descriptor.hooks =
            vec![HookSubscription::critical(HookEvent::BeforeTool, 3_000).with_priority(10)];
        descriptor
    }

    fn start(
        &self,
        _context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        let session = Arc::new(GateSession {
            gate: Arc::clone(&self.gate),
        });
        std::future::ready(Ok(SessionExports::new()
            .with_extension(Arc::clone(&session))
            .with_shutdown(session)))
    }
}

/// Two `configure` calls that overlap must never leave the saved on/off switch
/// disagreeing with the session that is actually running: the loser of the
/// race used to save its switch and then queue on the handle while the winner
/// started a session behind its back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_overlapping_configures_keep_the_switch_and_the_session_agreeing() -> anyhow::Result<()>
{
    let (kernel, _store) = kernel().await?;
    let gate = Arc::new(ShutdownGate::new());
    let handle = Arc::new(PluginHandle::local(Arc::new(GatePlugin {
        gate: Arc::clone(&gate),
    })));
    let plugin_id = kernel.register_plugin(handle.clone(), false).await?;

    // Pause the next shutdown inside the first configure.
    gate.armed.store(true, Ordering::SeqCst);
    let enabling = {
        let kernel = kernel.clone();
        let plugin_id = plugin_id.clone();
        tokio::spawn(async move {
            kernel
                .configure_plugin(
                    &plugin_id,
                    PluginConfig {
                        settings: Map::new(),
                        enabled: true,
                        approved_tools: Vec::new(),
                    },
                    None,
                )
                .await
        })
    };
    // Wait until the first configure is inside the gated shutdown.
    gate.started
        .acquire()
        .await
        .map_err(|error| anyhow::anyhow!("the gate never opened: {error}"))?
        .forget();

    // The second configure turns the plugin off while the first is paused.
    let disabling = {
        let kernel = kernel.clone();
        let plugin_id = plugin_id.clone();
        tokio::spawn(async move {
            kernel
                .configure_plugin(
                    &plugin_id,
                    PluginConfig {
                        settings: Map::new(),
                        enabled: false,
                        approved_tools: Vec::new(),
                    },
                    None,
                )
                .await
        })
    };

    // Give the second configure a moment to reach its own wait, then let the
    // first continue. Serialized, the second queues behind the first; un-
    // serialized, it has already saved the off switch and queues on the handle.
    tokio::time::sleep(Duration::from_millis(300)).await;
    gate.proceed.notify_one();

    let (first, second) = tokio::join!(enabling, disabling);
    first??;
    second??;

    // Whatever order the two configures took, the saved switch and the running
    // session must agree.
    let view = kernel
        .list_plugins()
        .into_iter()
        .find(|view| view.descriptor.id == plugin_id)
        .ok_or_else(|| anyhow::anyhow!("the plugin is listed"))?;
    let running = handle.extension().is_some();
    assert_eq!(
        view.enabled, running,
        "the saved switch (enabled={}) and the running session (running={running}) agree",
        view.enabled
    );
    Ok(())
}

/// A plugin whose session the test can kill while its factory stays up: the
/// host-side client asks the server to stop serving on a failed call, which is
/// a session death the disconnect watcher cannot tell from a crash.
struct FragilePlugin;

impl HostPlugin for FragilePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("remoc.fragile"),
            LocalizedText::Plain("Fragile".to_owned()),
            "0.1.0",
            LocalizedText::Plain("a plugin whose session can be killed".to_owned()),
        );
        descriptor.hooks =
            vec![HookSubscription::critical(HookEvent::BeforeTool, 3_000).with_priority(10)];
        descriptor
    }

    fn start(
        &self,
        _context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        std::future::ready(Ok(
            SessionExports::new().with_extension(Arc::new(FragileSession))
        ))
    }
}

struct FragileSession;

impl Extension for FragileSession {}

/// Kills the running session of `handle` while its factory stays up: the next
/// call on the extension client fails and, asked to, stops the server serving.
async fn kill_session(handle: &PluginHandle, call: &FrozenCall, ctx: &ToolApprovalContext) {
    let Some(mut extension) = handle.extension() else {
        panic!("the running session offers the hook");
    };
    extension.set_stop_on_error(true);
    let input = BeforeToolInput {
        call: call.clone(),
        context: ctx.clone(),
    };
    assert!(
        extension.before_tool(input).await.is_err(),
        "the default hook refuses the call, which stops the server"
    );
}

/// A plugin that tripped on a session death and was recovered through
/// `configure` must be watched again: a second session crash trips it too,
/// without waiting for the next call to notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recovered_plugin_is_watched_again_and_a_second_crash_trips_it() -> anyhow::Result<()> {
    let (kernel, _store) = kernel().await?;
    let handle = Arc::new(PluginHandle::local(Arc::new(FragilePlugin)));
    let plugin_id = kernel.register_plugin(handle.clone(), false).await?;
    let (call, ctx) = frozen_call("read_file");

    // First session death: the watcher armed at registration trips the plugin.
    kill_session(&handle, &call, &ctx).await;
    let tripped = wait_for_health(&kernel, &plugin_id, |health| {
        matches!(health, PluginHealth::Tripped { .. })
    })
    .await;
    assert!(tripped, "the first session death trips the plugin");

    // Recovery through configure: a fresh session starts and the plugin is
    // healthy again.
    kernel
        .configure_plugin(
            &plugin_id,
            PluginConfig {
                settings: Map::new(),
                enabled: true,
                approved_tools: Vec::new(),
            },
            None,
        )
        .await?;
    assert_eq!(
        view_health(&kernel, &plugin_id)?,
        PluginHealth::Healthy,
        "the recovered plugin is healthy"
    );

    // Second session death: only a re-armed watcher notices it.
    kill_session(&handle, &call, &ctx).await;
    let tripped = wait_for_health(&kernel, &plugin_id, |health| {
        matches!(health, PluginHealth::Tripped { .. })
    })
    .await;
    assert!(
        tripped,
        "a second crash after the recovery trips the plugin again: {:?}",
        view_health(&kernel, &plugin_id)?
    );
    Ok(())
}

/// A provider whose text-to-speech hands over a stream that never delivers:
/// the channel is engaged when the host starts reading, then held open without
/// a single byte sent.
struct HangingTtsPlugin {
    called: Arc<tokio::sync::Notify>,
}

impl HostPlugin for HangingTtsPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("remoc.hanging-tts"),
            LocalizedText::Plain("Hanging TTS".to_owned()),
            "0.1.0",
            LocalizedText::Plain("a tts provider whose stream never delivers".to_owned()),
        );
        descriptor.providers = vec![ProviderDecl {
            id: "hanging-tts".to_owned(),
            label: LocalizedText::Plain("hanging-tts".to_owned()),
            modalities: vec![Modality::Tts],
            settings: Vec::new(),
        }];
        descriptor
    }

    fn start(
        &self,
        _context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        let session = Arc::new(HangingTtsSession {
            called: Arc::clone(&self.called),
        });
        std::future::ready(Ok(SessionExports::new().with_model_provider(session)))
    }
}

struct HangingTtsSession {
    called: Arc<tokio::sync::Notify>,
}

impl ModelProvider for HangingTtsSession {
    async fn list_models(
        &self,
        _connection: ProviderConnectionConfig,
    ) -> Result<Vec<ProviderModelInfo>, ene_plugin_abi::host::ProviderRpcError> {
        Ok(vec![ProviderModelInfo {
            id: "tts-model".to_owned(),
            label: "tts model".to_owned(),
            modalities: vec![Modality::Tts],
            context_length: None,
            max_output_tokens: None,
            supports_images: false,
            supports_tools: false,
        }])
    }

    async fn probe(
        &self,
        _connection: ProviderConnectionConfig,
    ) -> Result<ProviderProbeResult, ene_plugin_abi::host::ProviderRpcError> {
        Ok(ProviderProbeResult {
            reachable: true,
            detail: None,
            models: Vec::new(),
        })
    }

    async fn tts(
        &self,
        _connection: ProviderConnectionConfig,
        _request: TtsRequest,
    ) -> Result<TtsAudio, ene_plugin_abi::host::ProviderRpcError> {
        let (mut sender, receiver) = binary_channel();
        let called = Arc::clone(&self.called);
        drop(tokio::spawn(async move {
            // Engage the channel exactly when the host starts reading it, then
            // hold it open without ever sending: the stream never delivers.
            if sender.get().await.is_ok() {
                called.notify_one();
                std::future::pending::<()>().await;
            }
        }));
        Ok(TtsAudio {
            pcm_s16le: receiver,
            sample_rate: 24_000,
            characters: 5,
        })
    }
}

/// Cancelling a tts call stops the read of the audio stream too: the call
/// answers the cancellation instead of sitting in the stream forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_tts_call_stops_reading_the_audio_stream() -> anyhow::Result<()> {
    let (kernel, _store) = kernel().await?;
    let called = Arc::new(tokio::sync::Notify::new());
    let handle = Arc::new(PluginHandle::local(Arc::new(HangingTtsPlugin {
        called: Arc::clone(&called),
    })));
    kernel.register_plugin(handle, false).await?;
    kernel
        .put_connection(
            StoredConnection {
                id: ConnectionId::from("tts-conn"),
                adapter: "hanging-tts".to_owned(),
                label: "hanging tts".to_owned(),
                endpoint: None,
                secret_slot: None,
                settings: Map::new(),
                is_local: false,
            },
            None,
            0,
        )
        .await?;
    kernel
        .put_model_assignments(vec![(
            StoredModelAssignment {
                slot: "tts".to_owned(),
                companion_id: None,
                connection_id: ConnectionId::from("tts-conn"),
                model_id: "tts-model".to_owned(),
                settings: Map::new(),
            },
            0,
        )])
        .await?;

    let cancel = CancellationToken::new();
    let call = {
        let router = kernel.router();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            router
                .tts(
                    "tts",
                    None,
                    TtsRequest {
                        model: "tts-model".to_owned(),
                        text: "hello".to_owned(),
                        voice_settings: Map::new(),
                        priority: ModelPriority::Interactive,
                    },
                    &cancel,
                )
                .await
        })
    };

    // Wait until the host has engaged the stream, then cancel: the read of the
    // audio must stop with the call.
    tokio::time::timeout(Duration::from_secs(5), called.notified())
        .await
        .map_err(|_| anyhow::anyhow!("the provider never handed over the stream"))?;
    cancel.cancel();

    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .map_err(|_| anyhow::anyhow!("the tts call kept reading the stream after the cancel"))??;
    assert!(
        result.is_err(),
        "a cancelled tts call answers the cancellation, not the audio: {result:?}"
    );
    Ok(())
}
